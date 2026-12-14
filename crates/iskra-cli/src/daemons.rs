//! `iskra daemons`: every `iskra-server` on this machine, including the ones an upgrade left
//! behind on an older protocol's socket, and stopping them once the user agrees (ADR-0016).

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use iskra_proto::daemons::{
    DaemonProbe, DaemonState, PROBE_TIMEOUT, others_summary, probe, probe_dir, probe_others,
};
use iskra_proto::{PROTOCOL_VERSION, default_socket_dir};

use crate::json::escape_str;

/// The binaries that came with a daemon: its own build of `iskra-gui` and `iskra`, which still
/// speak its protocol. Found next to `/proc/<pid>/exe`; `None` when that file was replaced since
/// (a `cargo build` over it), because the siblings then belong to another build.
struct Companions {
    gui: Option<PathBuf>,
    cli: Option<PathBuf>,
}

fn companions(pid: u32) -> Option<Companions> {
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    if exe.to_string_lossy().ends_with(" (deleted)") {
        return None;
    }
    let dir = exe.parent()?;
    let existing = |name: &str| Some(dir.join(name)).filter(|p| p.is_file());
    Some(Companions {
        gui: existing("iskra-gui"),
        cli: existing("iskra"),
    })
}

/// `true` when `pid` runs an `iskra-server` binary, so `stop` never signals anything else that
/// happens to listen on a socket in our directory.
fn is_iskra_server(pid: u32) -> bool {
    std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| {
        exe.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "iskra-server" || n == "iskra-server (deleted)")
    })
}

/// Stderr note for `iskra status` / `iskra ls`: sessions left on other daemons, if any.
pub fn print_others_note(current: &Path) {
    // Under `iskra remote`, `current` is a forwarded remote socket; local daemons are unrelated.
    if iskra_proto::remote::RemoteTarget::from_env().is_some() {
        return;
    }
    let probes = probe_others(&default_socket_dir(), current, PROBE_TIMEOUT);
    if let Some(summary) = others_summary(&probes, current) {
        eprintln!("note: {summary}; see `iskra daemons`");
    }
}

pub fn run(args: &[String], current: &Path) {
    match args.first().map(String::as_str) {
        None | Some("ls" | "list" | "--json") => {
            let mut json = false;
            let rest = match args.first().map(String::as_str) {
                Some("ls" | "list") => &args[1..],
                _ => args,
            };
            for a in rest {
                match a.as_str() {
                    "--json" => json = true,
                    other => {
                        crate::fail(format!("unknown argument `{other}` for `iskra daemons ls`"))
                    }
                }
            }
            list(json, current);
        }
        Some("stop") => {
            let mut yes = false;
            let mut target: Option<&str> = None;
            for a in &args[1..] {
                match a.as_str() {
                    "--yes" | "-y" => yes = true,
                    s if s.starts_with('-') => {
                        crate::fail(format!("unknown option `{s}` for `iskra daemons stop`"))
                    }
                    s if target.is_none() => target = Some(s),
                    s => crate::fail(format!(
                        "unexpected argument `{s}` for `iskra daemons stop`"
                    )),
                }
            }
            let Some(target) = target else {
                crate::fail("usage: iskra daemons stop <vN|old> [--yes]");
            };
            stop(target, yes, current);
        }
        Some("prune") => {
            if let Some(extra) = args.get(1) {
                crate::fail(format!(
                    "unexpected argument `{extra}` for `iskra daemons prune`"
                ));
            }
            prune(current);
        }
        Some(other) => crate::fail(format!(
            "unknown `iskra daemons` command `{other}` (expected ls, stop or prune)"
        )),
    }
}

fn all(current: &Path) -> Vec<DaemonProbe> {
    let mut probes = probe_dir(&default_socket_dir(), PROBE_TIMEOUT);
    // `ISKRA_SOCKET` may point outside the default directory.
    if !probes.iter().any(|p| p.socket == current) && current.exists() {
        probes.insert(
            0,
            DaemonProbe {
                state: probe(current, PROTOCOL_VERSION, PROBE_TIMEOUT),
                socket: current.to_path_buf(),
                version: PROTOCOL_VERSION,
            },
        );
    }
    probes
}

fn state_name(p: &DaemonProbe, current: &Path) -> &'static str {
    match p.state {
        DaemonState::Dead => "dead",
        DaemonState::Unresponsive { .. } => "unresponsive",
        DaemonState::Live { .. } if p.socket == current => "current",
        DaemonState::Live { .. } => "live",
    }
}

fn list(as_json: bool, current: &Path) {
    let probes = all(current);
    if as_json {
        println!("{}", to_json(&probes, current));
        return;
    }
    if probes.is_empty() {
        println!(
            "No iskra-server sockets in {}.",
            default_socket_dir().display()
        );
        return;
    }
    let (dead, running): (Vec<&DaemonProbe>, Vec<&DaemonProbe>) = probes
        .iter()
        .partition(|p| matches!(p.state, DaemonState::Dead));
    if !running.is_empty() {
        println!(
            "{:<8} {:<8} {:<13} {:<9} SOCKET",
            "VERSION", "PID", "STATE", "SESSIONS"
        );
    }
    for p in running {
        let sessions = match &p.state {
            DaemonState::Live {
                sessions: Some(s), ..
            } => s.len().to_string(),
            DaemonState::Live { sessions: None, .. } => "?".to_string(),
            _ => "-".to_string(),
        };
        println!(
            "{:<8} {:<8} {:<13} {:<9} {}",
            format!("v{}", p.version),
            p.pid().map_or("-".to_string(), |pid| pid.to_string()),
            state_name(p, current),
            sessions,
            p.socket.display()
        );
        if p.socket == current {
            continue;
        }
        if let DaemonState::Live {
            sessions: Some(sessions),
            ..
        } = &p.state
        {
            for s in sessions {
                println!(
                    "    {}\t{} tab(s)\t{} pane(s)\t{} client(s)",
                    s.name, s.tabs, s.panes, s.attached_clients
                );
            }
        }
        let comp = p.pid().filter(|_| p.is_live()).and_then(companions);
        if let Some(comp) = &comp {
            if p.version < iskra_proto::daemons::INVENTORY_SINCE
                && let Some(cli) = &comp.cli
            {
                print_old_sessions(cli, &p.socket);
            }
            if let Some(gui) = &comp.gui {
                println!(
                    "    attach: {} --socket {} --session <name>",
                    gui.display(),
                    p.socket.display()
                );
            }
        }
        println!("    stop:   iskra daemons stop v{}", p.version);
    }
    if !dead.is_empty() {
        let versions: Vec<String> = dead.iter().map(|p| format!("v{}", p.version)).collect();
        println!(
            "{} stale socket file(s) from daemons that are gone ({}); `iskra daemons prune` removes them",
            dead.len(),
            versions.join(", ")
        );
    }
}

/// Remove socket files nothing listens on any more.
fn prune(current: &Path) {
    let mut removed = 0;
    for p in all(current) {
        if matches!(p.state, DaemonState::Dead) && std::fs::remove_file(&p.socket).is_ok() {
            println!("removed {}", p.socket.display());
            removed += 1;
        }
    }
    if removed == 0 {
        println!("No stale sockets.");
    }
}

/// A pre-`Inventory` daemon cannot list its sessions to us, but its own `iskra ls` can.
fn print_old_sessions(cli: &Path, socket: &Path) {
    let Ok(out) = Command::new(cli)
        .arg("ls")
        .env("ISKRA_SOCKET", socket)
        .output()
    else {
        return;
    };
    if !out.status.success() {
        return;
    }
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        println!("    {line}");
    }
}

fn to_json(probes: &[DaemonProbe], current: &Path) -> String {
    let items: Vec<String> = probes
        .iter()
        .map(|p| {
            let sessions = match &p.state {
                DaemonState::Live {
                    sessions: Some(s), ..
                } => {
                    let s: Vec<String> = s
                        .iter()
                        .map(|s| {
                            format!(
                                "{{\"name\":{},\"tabs\":{},\"panes\":{},\"attached_clients\":{}}}",
                                escape_str(&s.name),
                                s.tabs,
                                s.panes,
                                s.attached_clients
                            )
                        })
                        .collect();
                    format!("[{}]", s.join(","))
                }
                _ => "null".to_string(),
            };
            format!(
                "{{\"version\":{},\"socket\":{},\"state\":{},\"pid\":{},\"sessions\":{}}}",
                p.version,
                escape_str(&p.socket.to_string_lossy()),
                escape_str(state_name(p, current)),
                p.pid().map_or("null".to_string(), |pid| pid.to_string()),
                sessions
            )
        })
        .collect();
    format!("[{}]", items.join(","))
}

fn stop(target: &str, yes: bool, current: &Path) {
    let probes = all(current);
    let chosen: Vec<&DaemonProbe> = if target == "old" {
        probes
            .iter()
            .filter(|p| p.socket != current && p.version < PROTOCOL_VERSION)
            .collect()
    } else {
        let version: u32 = target
            .strip_prefix('v')
            .unwrap_or(target)
            .parse()
            .unwrap_or_else(|_| crate::fail(format!("expected vN or `old`, got `{target}`")));
        probes.iter().filter(|p| p.version == version).collect()
    };
    if chosen.is_empty() {
        crate::fail(format!(
            "no iskra-server matches `{target}`; see `iskra daemons`"
        ));
    }
    if chosen.iter().any(|p| p.socket == current) {
        crate::fail(
            "refusing to stop the daemon this CLI talks to; close its sessions with `iskra kill-session`",
        );
    }

    let mut doomed = Vec::new();
    for p in &chosen {
        match p.state {
            DaemonState::Dead => {
                if target != "old" {
                    crate::fail(format!(
                        "v{} is not running; `iskra daemons prune` removes its socket file",
                        p.version
                    ));
                }
            }
            _ => {
                let Some(pid) = p.pid() else {
                    crate::fail(format!(
                        "cannot tell which process holds {}",
                        p.socket.display()
                    ));
                };
                if !is_iskra_server(pid) {
                    crate::fail(format!(
                        "pid {pid} on {} is not an iskra-server; not touching it",
                        p.socket.display()
                    ));
                }
                doomed.push((*p, pid));
            }
        }
    }

    if !doomed.is_empty() && !yes {
        for (p, pid) in &doomed {
            let what = match &p.state {
                DaemonState::Live {
                    sessions: Some(s), ..
                } => {
                    let names: Vec<&str> = s.iter().map(|s| s.name.as_str()).collect();
                    let panes: u32 = s.iter().map(|s| s.panes).sum();
                    format!(
                        "{} session(s) [{}], {panes} pane(s)",
                        s.len(),
                        names.join(", ")
                    )
                }
                _ => "its sessions".to_string(),
            };
            eprintln!(
                "iskra-server v{} (pid {pid}) will end {what}; every process in them gets SIGHUP.",
                p.version
            );
        }
        if !std::io::stdin().is_terminal() {
            crate::fail("not a terminal; pass --yes to stop without asking");
        }
        eprint!("Stop? [y/N] ");
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        let _ = std::io::stdin().lock().read_line(&mut answer);
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            crate::fail("not stopped");
        }
    }

    for (p, pid) in &doomed {
        // Re-verify right before signaling: if the prompt sat open, the daemon may have exited
        // and its pid been recycled by an unrelated process.
        match probe(&p.socket, p.version, PROBE_TIMEOUT) {
            DaemonState::Dead => {
                let _ = std::fs::remove_file(&p.socket);
                println!("iskra-server v{} (pid {pid}) already exited", p.version);
                continue;
            }
            DaemonState::Live { pid: live_pid, .. }
            | DaemonState::Unresponsive { pid: live_pid } => {
                if live_pid != Some(*pid) || !is_iskra_server(*pid) {
                    crate::fail(format!(
                        "process on {} changed since check (expected iskra-server pid {pid}); not touching it",
                        p.socket.display()
                    ));
                }
            }
        }
        // SAFETY: plain syscall on a pid we just verified still holds the socket and runs
        // `iskra-server`.
        let rc = unsafe { libc::kill(*pid as libc::pid_t, libc::SIGTERM) };
        let mut already_gone = false;
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                already_gone = true;
            } else {
                crate::fail(format!("kill {pid}: {err}"));
            }
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while !matches!(
            probe(&p.socket, p.version, PROBE_TIMEOUT),
            DaemonState::Dead
        ) {
            if Instant::now() >= deadline {
                crate::fail(format!("pid {pid} still listens on {}", p.socket.display()));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // SIGTERM ends the daemon without unlinking its socket.
        let _ = std::fs::remove_file(&p.socket);
        if already_gone {
            println!("iskra-server v{} (pid {pid}) already exited", p.version);
        } else {
            println!("stopped iskra-server v{} (pid {pid})", p.version);
        }
    }
    if doomed.is_empty() {
        println!("No older daemon is running.");
    }
}
