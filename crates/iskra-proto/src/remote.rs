//! Remote attach over SSH ([ADR-0014](../../../docs/adr/0014-remote-attach-over-ssh.md)).
//!
//! `iskra remote <host>` holds one OpenSSH control master and forwards a local Unix socket to the
//! remote `iskra-server` socket (`ssh -O forward -L local.sock:remote.sock`). Every GUI and CLI
//! connection then rides that master as its own SSH channel, speaking the unchanged wire protocol.
//! This module holds what both `iskra remote` and the GUI need: where the local socket and the
//! control socket live, and how to run `iskra` on the remote through the master.

use std::path::{Path, PathBuf};

/// Set by `iskra remote` for the processes it starts: the remote host as given.
pub const ENV_REMOTE: &str = "ISKRA_REMOTE";
/// Set by `iskra remote`: the OpenSSH control socket of the master.
pub const ENV_REMOTE_CONTROL: &str = "ISKRA_REMOTE_CONTROL";
/// The `ssh` program (default `ssh`).
pub const ENV_SSH: &str = "ISKRA_SSH";
/// The `iskra` binary on remote hosts (default `iskra`, found on the remote `$PATH`). The user's.
pub const ENV_REMOTE_BIN: &str = "ISKRA_REMOTE_BIN";
/// Set by `iskra remote`: the `iskra` binary on the host in [`ENV_REMOTE`], and on no other.
pub const ENV_REMOTE_HOST_BIN: &str = "ISKRA_REMOTE_HOST_BIN";

/// Exit code `iskra remote` uses when the remote host runs another wire protocol version
/// (`EX_PROTOCOL` from `<sysexits.h>`). The GUI reads it so a mismatched host is listed as
/// refused and not retried in the background (ADR-0029, point 21).
pub const EXIT_PROTOCOL_MISMATCH: i32 = 76;

/// A remote reached through an `iskra remote` control master.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteTarget {
    pub host: String,
    pub control: PathBuf,
    pub ssh: String,
    pub remote_bin: String,
}

impl RemoteTarget {
    /// The remote this process was started for by `iskra remote`, if any.
    pub fn from_env() -> Option<Self> {
        let host = non_empty_env(ENV_REMOTE)?;
        let control = PathBuf::from(non_empty_env(ENV_REMOTE_CONTROL)?);
        Some(Self {
            remote_bin: remote_bin(&host),
            host,
            control,
            ssh: ssh_program(),
        })
    }

    /// `ssh` arguments (without the program) for an operation on the control master, e.g.
    /// `["-O", "check"]`.
    pub fn control_args(&self, op: &[&str]) -> Vec<String> {
        let mut argv = vec!["-S".to_string(), self.control.display().to_string()];
        argv.extend(op.iter().map(|s| s.to_string()));
        argv.push("--".to_string());
        argv.push(self.host.clone());
        argv
    }

    /// `ssh` arguments (without the program) that run `iskra <args>` on the remote through the
    /// master. ssh joins everything after the host into one shell command line, so the remote
    /// command is passed as a single, quoted word.
    pub fn iskra_args<S: AsRef<str>>(&self, args: &[S]) -> Vec<String> {
        let mut words = vec![shell_quote(&self.remote_bin)];
        words.extend(args.iter().map(|a| shell_quote(a.as_ref())));
        vec![
            "-S".to_string(),
            self.control.display().to_string(),
            "-o".to_string(),
            "ControlMaster=no".to_string(),
            // ssh refuses a command next to one from the user's config.
            "-o".to_string(),
            "RemoteCommand=none".to_string(),
            "-T".to_string(),
            "--".to_string(),
            self.host.clone(),
            words.join(" "),
        ]
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// `$ISKRA_SSH` or `ssh`.
pub fn ssh_program() -> String {
    non_empty_env(ENV_SSH).unwrap_or_else(|| "ssh".to_string())
}

/// The `iskra` binary on `host`: the one `iskra remote` was given for it, `$ISKRA_REMOTE_BIN` or
/// `iskra`.
pub fn remote_bin(host: &str) -> String {
    remote_bin_from(host, non_empty_env)
}

fn remote_bin_from(host: &str, env: impl Fn(&str) -> Option<String>) -> String {
    let of_host = (env(ENV_REMOTE).as_deref() == Some(host))
        .then(|| env(ENV_REMOTE_HOST_BIN))
        .flatten();
    of_host
        .or_else(|| env(ENV_REMOTE_BIN))
        .unwrap_or_else(|| "iskra".to_string())
}

/// Quote `s` as one POSIX shell word.
pub fn shell_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'-' | b'_' | b'.' | b'/' | b':' | b'=' | b'%' | b'+' | b',' | b'@'
                )
        });
    if plain {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// The local socket and control socket for `host`, both in `dir`.
///
/// Unix socket paths are limited to 108 bytes, and ssh briefly binds the control path with a
/// 17-character suffix, so the host part is shortened and made unique with a hash.
pub fn remote_paths(dir: &Path, host: &str) -> (PathBuf, PathBuf) {
    let tag = host_tag(host);
    (
        dir.join(format!("{tag}-v{}.sock", crate::PROTOCOL_VERSION)),
        dir.join(format!("{tag}.ctl")),
    )
}

/// Directory for remote sockets: `$XDG_RUNTIME_DIR/iskra/remote`. Deliberately not derived
/// from `$ISKRA_SOCKET`, which `iskra remote --detach` points at a forwarded socket.
pub fn remote_dir() -> PathBuf {
    match std::env::var("XDG_RUNTIME_DIR") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir).join("iskra").join("remote"),
        _ => crate::fallback_tmp_socket_dir().join("remote"),
    }
}

fn host_tag(host: &str) -> String {
    let clean: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(24)
        .collect();
    // FNV-1a, so `a@b` and `a_b` (same cleaned name) don't share a socket.
    let hash = host.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("{clean}-{:08x}", hash as u32)
}

/// What `iskra ensure-server` prints on its one line of stdout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsuredServer {
    pub socket: PathBuf,
    pub protocol: u32,
}

impl EnsuredServer {
    pub fn to_line(&self) -> String {
        format!(
            "socket={} protocol={}",
            self.socket.display(),
            self.protocol
        )
    }

    /// Parse the last `socket=… protocol=…` line of `out` (login banners may come first).
    pub fn parse(out: &str) -> Option<Self> {
        out.lines().rev().find_map(|line| {
            let rest = line.trim().strip_prefix("socket=")?;
            let (socket, protocol) = rest.rsplit_once(" protocol=")?;
            Some(Self {
                socket: PathBuf::from(socket),
                protocol: protocol.trim().parse().ok()?,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_binary_of_one_host_is_not_looked_for_on_another() {
        let env = |name: &str| match name {
            ENV_REMOTE => Some("box".to_string()),
            ENV_REMOTE_HOST_BIN => Some("/home/me/iskra".to_string()),
            _ => None,
        };
        assert_eq!(remote_bin_from("box", env), "/home/me/iskra");
        assert_eq!(remote_bin_from("gpu", env), "iskra");
        let own = |name: &str| match name {
            ENV_REMOTE_BIN => Some("/opt/iskra".to_string()),
            _ => env(name),
        };
        assert_eq!(remote_bin_from("box", own), "/home/me/iskra");
        assert_eq!(remote_bin_from("gpu", own), "/opt/iskra");
    }

    #[test]
    fn quotes_shell_words() {
        assert_eq!(shell_quote("fork"), "fork");
        assert_eq!(shell_quote("%12"), "%12");
        assert_eq!(
            shell_quote("/nix/store/x-iskra/bin/iskra"),
            "/nix/store/x-iskra/bin/iskra"
        );
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's $HOME"), r"'it'\''s $HOME'");
    }

    #[test]
    fn runs_iskra_on_the_remote_as_one_quoted_command() {
        let t = RemoteTarget {
            host: "box".into(),
            control: PathBuf::from("/run/user/1/iskra/remote/box.ctl"),
            ssh: "ssh".into(),
            remote_bin: "iskra".into(),
        };
        assert_eq!(
            t.iskra_args(&["layout-apply", "dev env", "--session", "main"]),
            vec![
                "-S",
                "/run/user/1/iskra/remote/box.ctl",
                "-o",
                "ControlMaster=no",
                "-o",
                "RemoteCommand=none",
                "-T",
                "--",
                "box",
                "iskra layout-apply 'dev env' --session main",
            ]
        );
        assert_eq!(
            t.control_args(&["-O", "check"]),
            vec![
                "-S",
                "/run/user/1/iskra/remote/box.ctl",
                "-O",
                "check",
                "--",
                "box"
            ]
        );
    }

    #[test]
    fn remote_paths_are_short_and_distinct() {
        let dir = Path::new("/run/user/1000/iskra/remote");
        let (sock, ctl) = remote_paths(dir, "me@build.example.com");
        assert!(sock.starts_with(dir) && ctl.starts_with(dir));
        assert!(
            sock.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("me_build.example.com-")
        );
        let long = "x".repeat(300);
        let (sock, ctl) = remote_paths(dir, &long);
        assert!(sock.as_os_str().len() < 90 && ctl.as_os_str().len() + 17 < 108);
        assert_ne!(remote_paths(dir, "a@b").0, remote_paths(dir, "a_b").0);
    }

    #[test]
    fn parses_ensure_line_after_a_banner() {
        let out = "Welcome to box\nsocket=/run/user/1000/iskra/server-v29.sock protocol=29\n";
        assert_eq!(
            EnsuredServer::parse(out),
            Some(EnsuredServer {
                socket: PathBuf::from("/run/user/1000/iskra/server-v29.sock"),
                protocol: 29,
            })
        );
        let line = EnsuredServer {
            socket: PathBuf::from("/tmp/a b/s.sock"),
            protocol: 7,
        }
        .to_line();
        assert_eq!(
            EnsuredServer::parse(&line).unwrap().socket,
            PathBuf::from("/tmp/a b/s.sock")
        );
        assert_eq!(
            EnsuredServer::parse("iskra (proto v12)\n\nUsage: ..."),
            None
        );
    }
}
