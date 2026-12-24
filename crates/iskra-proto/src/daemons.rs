//! Finding every `iskra-server` on this machine, including daemons an older build left running.
//!
//! Each protocol version listens on its own `server-v{N}.sock`, so after an upgrade the previous
//! daemon keeps its sessions on a socket the new client never opens (ADR-0016). This module
//! scans the socket directory and asks each daemon only what every version can answer: the
//! frozen `Hello`/`Welcome` exchange (unchanged since v1) and, from v31, `Inventory`. The pid comes
//! from `SO_PEERCRED`, so it is known for any version.

use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::framing::{read_frame_blocking, write_frame_blocking};
use crate::{ClientMsg, InventorySession, PROTOCOL_VERSION, ServerMsg};

/// First protocol version whose daemons answer `ClientMsg::Inventory`.
pub const INVENTORY_SINCE: u32 = 31;

/// How long one daemon gets to answer before it counts as unresponsive.
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// `server-v{version}.sock`.
pub fn socket_file_name(version: u32) -> String {
    format!("server-v{version}.sock")
}

/// The protocol version in a `server-v{N}.sock` file name.
pub fn parse_socket_file_name(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("server-v")?.strip_suffix(".sock")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// The file name the daemon on `socket` saves its sessions under (ADR-0036): the whole path, as
/// daemons of the same version can run in several directories.
pub fn saved_sessions_file_name(socket: &Path) -> String {
    format!("{}.json", socket.to_string_lossy().replace('/', "%"))
}

/// Where the daemon on `socket` saves its sessions. `None` for a socket not named by
/// [`socket_file_name`]: that daemon was started for something of its own, such as a test.
pub fn saved_sessions_path(socket: &Path) -> Option<PathBuf> {
    parse_socket_file_name(socket.file_name()?.to_str()?)?;
    let dir = crate::logs::log_dir()?.join("sessions");
    Some(dir.join(saved_sessions_file_name(socket)))
}

/// Where the daemon on `socket` keeps the history of shell commands (ADR-0038): one file for every
/// version. `None` for a socket not named by [`socket_file_name`], as above.
pub fn history_path(socket: &Path) -> Option<PathBuf> {
    parse_socket_file_name(socket.file_name()?.to_str()?)?;
    Some(crate::logs::log_dir()?.join("history.db"))
}

/// One `server-v{N}.sock` and what answered on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonProbe {
    pub socket: PathBuf,
    /// From the file name.
    pub version: u32,
    pub state: DaemonState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonState {
    /// Nothing listens: the daemon died without removing its socket file.
    Dead,
    /// Something accepted the connection but did not answer the handshake in time.
    Unresponsive { pid: Option<u32> },
    Live {
        pid: Option<u32>,
        /// `None` for daemons older than [`INVENTORY_SINCE`], which cannot list their sessions.
        sessions: Option<Vec<InventorySession>>,
    },
}

impl DaemonProbe {
    pub fn pid(&self) -> Option<u32> {
        match &self.state {
            DaemonState::Dead => None,
            DaemonState::Unresponsive { pid } | DaemonState::Live { pid, .. } => *pid,
        }
    }

    pub fn is_live(&self) -> bool {
        matches!(self.state, DaemonState::Live { .. })
    }
}

/// Probe every `server-v{N}.sock` in `dir`, newest version first. A missing `dir` is no daemons.
pub fn probe_dir(dir: &Path, timeout: Duration) -> Vec<DaemonProbe> {
    probe_files(socket_files(dir), timeout)
}

/// [`probe_dir`] without asking the daemon at `current`, which the caller talks to anyway.
pub fn probe_others(dir: &Path, current: &Path, timeout: Duration) -> Vec<DaemonProbe> {
    let mut files = socket_files(dir);
    files.retain(|(_, path)| path != current);
    probe_files(files, timeout)
}

fn socket_files(dir: &Path) -> Vec<(u32, PathBuf)> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    // SAFETY: `geteuid` has no preconditions and never fails.
    let euid = unsafe { libc::geteuid() };
    let mut found: Vec<(u32, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let version = parse_socket_file_name(e.file_name().to_str()?)?;
            let path = e.path();
            let meta = std::fs::symlink_metadata(&path).ok()?;
            if !meta.file_type().is_socket() || meta.uid() != euid {
                return None;
            }
            Some((version, path))
        })
        .collect();
    found.sort_by_key(|(version, _)| std::cmp::Reverse(*version));
    found
}

fn probe_files(files: Vec<(u32, PathBuf)>, timeout: Duration) -> Vec<DaemonProbe> {
    files
        .into_iter()
        .map(|(version, socket)| DaemonProbe {
            state: probe(&socket, version, timeout),
            socket,
            version,
        })
        .collect()
}

/// Ask the daemon behind `socket`, which speaks protocol `version`, whether it is alive and what
/// it holds.
pub fn probe(socket: &Path, version: u32, timeout: Duration) -> DaemonState {
    let mut stream = match UnixStream::connect(socket) {
        Ok(s) => s,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) =>
        {
            return DaemonState::Dead;
        }
        Err(_) => return DaemonState::Unresponsive { pid: None },
    };
    let Some(pid) = peer_pid(&stream) else {
        return DaemonState::Unresponsive { pid: None };
    };
    match ask(&mut stream, version, timeout) {
        Ok(sessions) => DaemonState::Live {
            pid: Some(pid),
            sessions,
        },
        Err(_) => DaemonState::Unresponsive { pid: Some(pid) },
    }
}

fn ask(
    stream: &mut UnixStream,
    version: u32,
    timeout: Duration,
) -> io::Result<Option<Vec<InventorySession>>> {
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let unexpected = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_string());
    if version >= INVENTORY_SINCE {
        write_frame_blocking(stream, &ClientMsg::Inventory)?;
        match read_frame_blocking::<_, ServerMsg>(stream)? {
            Some(ServerMsg::Inventory(inv)) => Ok(Some(inv.sessions)),
            _ => Err(unexpected("no Inventory reply")),
        }
    } else {
        // Older daemons only share `Hello`/`Welcome` with us; greet them in their own version.
        write_frame_blocking(
            stream,
            &ClientMsg::Hello {
                protocol_version: version,
            },
        )?;
        match read_frame_blocking::<_, ServerMsg>(stream)? {
            Some(ServerMsg::Welcome { .. }) => Ok(None),
            _ => Err(unexpected("no Welcome reply")),
        }
    }
}

/// The pid of the process listening on the other end, from `SO_PEERCRED`.
fn peer_pid(stream: &UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for writes and `len` holds `cred`'s size, as
    // `getsockopt(SO_PEERCRED)` requires; the fd is open for the life of `stream`.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    // SAFETY: `geteuid` has no preconditions and never fails.
    let euid = unsafe { libc::geteuid() };
    (rc == 0 && cred.pid > 0 && cred.uid == euid).then(|| cred.pid.unsigned_abs())
}

/// Daemons other than the one at `current` that still hold sessions, worth telling the user about.
pub fn others<'a>(probes: &'a [DaemonProbe], current: &Path) -> Vec<&'a DaemonProbe> {
    probes
        .iter()
        .filter(|p| p.socket != current && p.is_live())
        .collect()
}

/// One line for the user about live daemons other than `current`, or `None` when there are none.
///
/// e.g. `3 sessions on an older iskra-server (v28)`.
pub fn others_summary(probes: &[DaemonProbe], current: &Path) -> Option<String> {
    let others = others(probes, current);
    if others.is_empty() {
        return None;
    }
    let mut versions: Vec<String> = others.iter().map(|p| format!("v{}", p.version)).collect();
    versions.dedup();
    let which = if others.iter().all(|p| p.version < PROTOCOL_VERSION) {
        "an older"
    } else {
        "another"
    };
    let noun = if others.len() == 1 {
        format!("{which} iskra-server")
    } else {
        format!("{} other iskra-servers", others.len())
    };
    let known: Option<usize> = others
        .iter()
        .map(|p| match &p.state {
            DaemonState::Live {
                sessions: Some(s), ..
            } => Some(s.len()),
            _ => None,
        })
        .sum();
    let versions = versions.join(", ");
    Some(match known {
        Some(0) => format!("{noun} ({versions}) is running with no sessions"),
        Some(1) => format!("1 session on {noun} ({versions})"),
        Some(n) => format!("{n} sessions on {noun} ({versions})"),
        None => format!("sessions on {noun} ({versions})"),
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::thread;

    use super::*;
    use crate::framing::{read_frame_blocking, write_frame_blocking};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("iskra-daemons-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A daemon from before `Inventory`: it only knows `Hello`, in its own version.
    fn fake_old_daemon(socket: &Path, version: u32) -> thread::JoinHandle<()> {
        let listener = UnixListener::bind(socket).unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            match read_frame_blocking::<_, ClientMsg>(&mut stream).unwrap() {
                Some(ClientMsg::Hello { protocol_version }) if protocol_version == version => {
                    write_frame_blocking(
                        &mut stream,
                        &ServerMsg::Welcome {
                            protocol_version: version,
                        },
                    )
                    .unwrap();
                }
                other => panic!("old daemon got {other:?}"),
            }
        })
    }

    #[test]
    fn socket_file_names_round_trip() {
        assert_eq!(socket_file_name(28), "server-v28.sock");
        assert_eq!(parse_socket_file_name("server-v28.sock"), Some(28));
        assert_eq!(parse_socket_file_name("server-v.sock"), None);
        assert_eq!(parse_socket_file_name("server-v2x.sock"), None);
        assert_eq!(parse_socket_file_name("server-v-1.sock"), None);
        assert_eq!(parse_socket_file_name("other.sock"), None);
    }

    #[test]
    fn finds_old_live_daemon_and_dead_socket_file() {
        let dir = temp_dir("scan");
        let old = dir.join(socket_file_name(27));
        let server = fake_old_daemon(&old, 27);
        // A socket file whose listener is gone, as a crashed daemon leaves it.
        drop(UnixListener::bind(dir.join(socket_file_name(12))).unwrap());
        std::fs::write(dir.join("unrelated.txt"), "").unwrap();

        let probes = probe_dir(&dir, Duration::from_secs(5));
        server.join().unwrap();

        assert_eq!(probes.len(), 2);
        assert_eq!(probes[0].version, 27);
        assert_eq!(
            probes[0].state,
            DaemonState::Live {
                pid: Some(std::process::id()),
                sessions: None,
            }
        );
        assert_eq!(probes[1].version, 12);
        assert_eq!(probes[1].state, DaemonState::Dead);

        let current = dir.join(socket_file_name(PROTOCOL_VERSION));
        assert_eq!(
            others_summary(&probes, &current).as_deref(),
            Some("sessions on an older iskra-server (v27)")
        );
        assert_eq!(others_summary(&probes, &probes[0].socket), None);
        assert!(
            probe_others(&dir, &probes[0].socket, PROBE_TIMEOUT)
                .iter()
                .all(|p| p.version == 12)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_dir_has_no_daemons() {
        assert!(probe_dir(Path::new("/nonexistent/iskra"), PROBE_TIMEOUT).is_empty());
    }

    #[test]
    fn summary_counts_known_sessions() {
        let live = |version: u32, sessions: usize| DaemonProbe {
            socket: PathBuf::from(socket_file_name(version)),
            version,
            state: DaemonState::Live {
                pid: Some(1),
                sessions: Some(
                    (0..sessions)
                        .map(|i| InventorySession {
                            name: format!("s{i}"),
                            tabs: 1,
                            panes: 1,
                            attached_clients: 0,
                        })
                        .collect(),
                ),
            },
        };
        let current = PathBuf::from(socket_file_name(PROTOCOL_VERSION));
        let older = PROTOCOL_VERSION - 1;
        assert_eq!(
            others_summary(&[live(older, 3)], &current).as_deref(),
            Some(format!("3 sessions on an older iskra-server (v{older})").as_str())
        );
        assert_eq!(
            others_summary(&[live(PROTOCOL_VERSION + 1, 1), live(older, 1)], &current).as_deref(),
            Some(
                format!(
                    "2 sessions on 2 other iskra-servers (v{}, v{older})",
                    PROTOCOL_VERSION + 1
                )
                .as_str()
            )
        );
        assert_eq!(
            others_summary(&[live(older, 0)], &current).as_deref(),
            Some(format!("an older iskra-server (v{older}) is running with no sessions").as_str())
        );
    }
}
