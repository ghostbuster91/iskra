//! `iskra daemons`: every `iskra-server` on this machine, including the ones an upgrade left
//! behind on an older protocol's socket, and stopping them once the user agrees (ADR-0016).

use std::io::{BufRead, IsTerminal, Write};
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use iskra_proto::daemons::{
    DaemonProbe, DaemonState, PROBE_TIMEOUT, others_summary, probe, probe_dir, probe_others,
};
use iskra_proto::{PROTOCOL_VERSION, default_socket_dir};

use serde_json::{Value, json};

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
    crate::remote::refuse_in_a_remote_shell("`iskra daemons`").unwrap_or_else(|e| crate::fail(e));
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
            let mut list_targets = false;
            let mut target: Option<&str> = None;
            for a in &args[1..] {
                match a.as_str() {
                    "--yes" | "-y" => yes = true,
                    "--list-targets" => list_targets = true,
                    s if s.starts_with('-') => {
                        crate::fail(format!("unknown option `{s}` for `iskra daemons stop`"))
                    }
                    s if target.is_none() => target = Some(s),
                    s => crate::fail(format!(
                        "unexpected argument `{s}` for `iskra daemons stop`"
                    )),
                }
            }
            if list_targets {
                if yes || target.is_some() {
                    crate::fail("`--list-targets` only lists; it takes no daemon and no `--yes`");
                }
                for (target, description) in stop_targets(&all(current), current, is_iskra_server) {
                    println!("{target}\t{description}");
                }
                return;
            }
            let Some(target) = target else {
                crate::fail("usage: iskra daemons stop (<vN|old> [--yes] | --list-targets)");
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
    let is_socket = |path| std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket());
    if !probes.iter().any(|p| p.socket == current) && is_socket(current) {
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
    Value::Array(
        probes
            .iter()
            .map(|p| {
                let sessions = match &p.state {
                    DaemonState::Live {
                        sessions: Some(s), ..
                    } => Value::Array(
                        s.iter()
                            .map(|s| {
                                json!({
                                    "name": s.name,
                                    "tabs": s.tabs,
                                    "panes": s.panes,
                                    "attached_clients": s.attached_clients,
                                })
                            })
                            .collect(),
                    ),
                    _ => Value::Null,
                };
                json!({
                    "version": p.version,
                    "socket": p.socket.to_string_lossy(),
                    "state": state_name(p, current),
                    "pid": p.pid(),
                    "sessions": sessions,
                })
            })
            .collect(),
    )
    .to_string()
}

/// The running daemons `target` (`vN` or `old`) names, with their pids, or why `stop` refuses it.
fn resolve_stop<'a>(
    target: &str,
    probes: &'a [DaemonProbe],
    current: &Path,
    is_server: impl Fn(u32) -> bool,
) -> Result<Vec<(&'a DaemonProbe, u32)>, String> {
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
            .map_err(|_| format!("expected vN or `old`, got `{target}`"))?;
        probes.iter().filter(|p| p.version == version).collect()
    };
    if chosen.is_empty() {
        return Err(format!(
            "no iskra-server matches `{target}`; see `iskra daemons`"
        ));
    }
    if chosen.iter().any(|p| p.socket == current) {
        return Err(
            "refusing to stop the daemon this CLI talks to; close its sessions with `iskra kill-session`"
                .to_string(),
        );
    }

    let mut doomed = Vec::new();
    for p in chosen {
        if matches!(p.state, DaemonState::Dead) {
            if target != "old" {
                return Err(format!(
                    "v{} is not running; `iskra daemons prune` removes its socket file",
                    p.version
                ));
            }
            continue;
        }
        let Some(pid) = p.pid() else {
            return Err(format!(
                "cannot tell which process holds {}",
                p.socket.display()
            ));
        };
        if !is_server(pid) {
            return Err(format!(
                "pid {pid} on {} is not an iskra-server; not touching it",
                p.socket.display()
            ));
        }
        doomed.push((p, pid));
    }
    Ok(doomed)
}

/// Every target `stop` would act on, with a description, for shell completion. Each one goes
/// through [`resolve_stop`], so what is offered is what `stop` accepts.
fn stop_targets(
    probes: &[DaemonProbe],
    current: &Path,
    is_server: impl Fn(u32) -> bool,
) -> Vec<(String, String)> {
    let accepts = |target: &str| {
        resolve_stop(target, probes, current, &is_server).is_ok_and(|doomed| !doomed.is_empty())
    };
    let mut targets: Vec<(String, String)> = probes
        .iter()
        .map(|p| {
            let description = match &p.state {
                DaemonState::Live {
                    sessions: Some(s), ..
                } => format!("{} session(s)", s.len()),
                _ => state_name(p, current).to_string(),
            };
            (format!("v{}", p.version), description)
        })
        .filter(|(target, _)| accepts(target))
        .collect();
    if accepts("old") {
        targets.push(("old".to_string(), "every older daemon".to_string()));
    }
    targets
}

/// Remove what a daemon that was to be stopped has left.
fn forget(socket: &Path) {
    // One from before v60 ends on SIGTERM without unlinking its socket.
    let _ = std::fs::remove_file(socket);
    // Its sessions were to end, so the next daemon must not bring them back.
    if let Some(saved) = iskra_proto::daemons::saved_sessions_path(socket) {
        let _ = std::fs::remove_file(saved);
    }
}

fn stop(target: &str, yes: bool, current: &Path) {
    let probes = all(current);
    let doomed = resolve_stop(target, &probes, current, is_iskra_server)
        .unwrap_or_else(|reason| crate::fail(reason));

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
                forget(&p.socket);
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
        forget(&p.socket);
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

#[cfg(test)]
mod tests {
    use iskra_proto::InventorySession;

    use super::*;

    const OLDER: u32 = PROTOCOL_VERSION - 1;
    const NEWER: u32 = PROTOCOL_VERSION + 1;

    fn daemon(version: u32, state: DaemonState) -> DaemonProbe {
        DaemonProbe {
            socket: PathBuf::from(format!("/run/server-v{version}.sock")),
            version,
            state,
        }
    }

    fn live(version: u32, sessions: Option<usize>) -> DaemonProbe {
        let session = |i| InventorySession {
            name: format!("s{i}"),
            tabs: 1,
            panes: 1,
            attached_clients: 0,
        };
        daemon(
            version,
            DaemonState::Live {
                pid: Some(version),
                sessions: sessions.map(|n| (0..n).map(session).collect()),
            },
        )
    }

    /// `target description` per line, when every pid runs an `iskra-server`.
    fn targets(probes: &[DaemonProbe], current: &Path) -> Vec<String> {
        stop_targets(probes, current, |_| true)
            .into_iter()
            .map(|(target, description)| format!("{target} {description}"))
            .collect()
    }

    #[test]
    fn stop_targets_are_the_running_daemons_but_the_current_one() {
        let current = live(PROTOCOL_VERSION, Some(1));
        let probes = [
            live(NEWER, Some(0)),
            current.clone(),
            live(OLDER, Some(2)),
            live(30, None),
            daemon(29, DaemonState::Unresponsive { pid: Some(29) }),
            daemon(28, DaemonState::Dead),
        ];
        assert_eq!(
            targets(&probes, &current.socket),
            [
                format!("v{NEWER} 0 session(s)"),
                format!("v{OLDER} 2 session(s)"),
                "v30 live".to_string(),
                "v29 unresponsive".to_string(),
                "old every older daemon".to_string(),
            ]
        );
    }

    #[test]
    fn old_is_a_stop_target_only_when_something_older_runs() {
        let current = live(PROTOCOL_VERSION, Some(1));
        let probes = [
            live(NEWER, Some(1)),
            current.clone(),
            daemon(OLDER, DaemonState::Dead),
        ];
        assert_eq!(
            targets(&probes, &current.socket),
            [format!("v{NEWER} 1 session(s)")]
        );
        // No daemon of our own version is needed to tell what is older.
        assert_eq!(
            targets(&[live(OLDER, Some(1))], &current.socket),
            [
                format!("v{OLDER} 1 session(s)"),
                "old every older daemon".to_string()
            ]
        );
    }

    #[test]
    fn stop_targets_leave_out_what_stop_refuses() {
        // `ISKRA_SOCKET` outside the default directory: `vN` would name the current daemon too.
        let current = DaemonProbe {
            socket: PathBuf::from("/elsewhere/iskra.sock"),
            ..live(PROTOCOL_VERSION, Some(1))
        };
        let probes = [current.clone(), live(PROTOCOL_VERSION, Some(1))];
        assert!(targets(&probes, &current.socket).is_empty());

        let no_pid = [daemon(OLDER, DaemonState::Unresponsive { pid: None })];
        assert!(targets(&no_pid, &current.socket).is_empty());

        let not_a_server = [live(OLDER, Some(1))];
        assert!(stop_targets(&not_a_server, &current.socket, |_| false).is_empty());
    }
}
