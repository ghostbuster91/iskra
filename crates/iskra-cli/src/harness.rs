//! Headless TUI harness verbs: `iskra new-session` (sized, optionally hidden client-less
//! sessions), `iskra resize-session`, and the screen-content half of `iskra wait`
//! (`--screen-contains` / `--stable`).

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
use iskra_proto::{ClientMsg, PaneId, ServerMsg, WireViewport};

use crate::{connect_handshake, fail, fail_code};

/// Default size of a client-less session when `--size` isn't given.
const DEFAULT_SIZE: (u16, u16) = (80, 24);
/// How often `wait --screen-contains` re-captures the viewport.
const SCREEN_POLL: Duration = Duration::from_millis(50);

/// Parse `COLSxROWS` (e.g. `100x30`).
pub(crate) fn parse_size(raw: &str) -> Result<(u16, u16), String> {
    let (c, r) = raw
        .split_once(['x', 'X'])
        .ok_or_else(|| format!("invalid size `{raw}` (expected COLSxROWS, e.g. 100x30)"))?;
    let parse = |v: &str| {
        v.parse::<u16>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| format!("invalid size `{raw}` (expected COLSxROWS, e.g. 100x30)"))
    };
    Ok((parse(c)?, parse(r)?))
}

pub(crate) fn run_new_session(socket: &Path, args: &[String]) {
    let mut name: Option<String> = None;
    let mut size: Option<(u16, u16)> = None;
    let mut cwd: Option<String> = None;
    let mut hidden = false;
    let mut as_json = false;
    let mut command: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--size" => {
                i += 1;
                let raw = args
                    .get(i)
                    .unwrap_or_else(|| fail("missing value after --size"));
                size = Some(parse_size(raw).unwrap_or_else(|e| fail(e)));
            }
            "--cwd" => {
                i += 1;
                cwd = Some(
                    args.get(i)
                        .cloned()
                        .unwrap_or_else(|| fail("missing value after --cwd")),
                );
            }
            "--hidden" => hidden = true,
            "--json" => as_json = true,
            "--" => {
                command = args[i + 1..].to_vec();
                break;
            }
            other if !other.starts_with('-') && name.is_none() => name = Some(other.to_string()),
            other => fail(format!("unknown flag `{other}` for `iskra new-session`")),
        }
        i += 1;
    }
    let name = name.unwrap_or_else(|| {
        fail("usage: iskra new-session <name> [--size COLSxROWS] [--cwd D] [--hidden] [--json] [-- cmd...]")
    });
    let (cols, rows) = size.unwrap_or(DEFAULT_SIZE);
    let cwd = match cwd {
        Some(raw) => {
            let expanded = iskra_config::agents::expand_path(&raw, &|k| std::env::var(k).ok())
                .unwrap_or_else(|e| fail(e));
            let path = std::path::PathBuf::from(expanded);
            let abs = if path.is_absolute() {
                path
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|e| fail(format!("cannot resolve --cwd: {e}")))
                    .join(path)
            };
            Some(abs.to_string_lossy().into_owned())
        }
        None => std::env::current_dir()
            .ok()
            .map(|p| p.to_string_lossy().into_owned()),
    };
    match crate::rpc(
        socket,
        ClientMsg::NewSession {
            name: name.clone(),
            cols,
            rows,
            cwd,
            command,
            pinned: size.is_some(),
            hidden,
        },
    ) {
        Ok(ServerMsg::PaneCreated { session, tab, pane }) => {
            if as_json {
                println!(
                    "{}",
                    serde_json::json!({
                        "session": session.0,
                        "session_name": name,
                        "tab": tab.0,
                        "pane": pane.0,
                        "cols": cols,
                        "rows": rows,
                    })
                );
            } else {
                println!(
                    "session={} name={name} tab={} pane={} size={cols}x{rows}",
                    session.0, tab.0, pane.0
                );
            }
        }
        Ok(ServerMsg::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected reply: {other:?}")),
        Err(e) => fail(e),
    }
}

/// `iskra resize-session <session> <COLSxROWS>`: set a session's viewport without a window.
pub(crate) fn run_resize_session(socket: &Path, args: &[String]) {
    let [session, size] = args else {
        fail("usage: iskra resize-session <session> <COLSxROWS>")
    };
    let (cols, rows) = parse_size(size).unwrap_or_else(|e| fail(e));
    match crate::rpc(
        socket,
        ClientMsg::ResizeSession {
            session: session.clone(),
            viewport: WireViewport::for_grid(cols, rows, 8, 16),
        },
    ) {
        Ok(ServerMsg::Ok) => {}
        Ok(ServerMsg::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected reply: {other:?}")),
        Err(e) => fail(e),
    }
}

/// Condition for `iskra wait --screen-contains TEXT [--stable MS]`, fed one capture at a time.
#[derive(Debug)]
pub(crate) struct ScreenWait {
    needle: Option<String>,
    stable: Option<Duration>,
    last: Option<(String, Instant)>,
}

impl ScreenWait {
    pub(crate) fn new(needle: Option<String>, stable: Option<Duration>) -> Self {
        Self {
            needle,
            stable,
            last: None,
        }
    }

    /// Record a capture taken at `now`; `true` once the screen contains the needle (if any)
    /// and hasn't changed for the `stable` window (if any).
    pub(crate) fn observe(&mut self, screen: &str, now: Instant) -> bool {
        let since = match &self.last {
            Some((prev, since)) if prev == screen => *since,
            _ => {
                self.last = Some((screen.to_string(), now));
                now
            }
        };
        let contains = self.needle.as_deref().is_none_or(|n| screen.contains(n));
        let settled = self.stable.is_none_or(|d| now.duration_since(since) >= d);
        contains && settled
    }
}

fn roundtrip_with_deadline(
    stream: &mut UnixStream,
    msg: &ClientMsg,
    deadline: Option<Instant>,
) -> Result<ServerMsg, (i32, String)> {
    if let Some(d) = deadline {
        let rem = d.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err((124, "timeout".to_string()));
        }
        stream
            .set_read_timeout(Some(rem))
            .map_err(|e| (1, e.to_string()))?;
        stream
            .set_write_timeout(Some(rem))
            .map_err(|e| (1, e.to_string()))?;
    }
    write_frame_blocking(stream, msg).map_err(|e| {
        if matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) {
            (124, "timeout".to_string())
        } else {
            (1, e.to_string())
        }
    })?;
    match read_frame_blocking::<_, ServerMsg>(stream) {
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

/// Poll `CapturePane` on one connection until `cond` holds. Exit 124 on timeout, 7 when the
/// pane is gone.
pub(crate) fn wait_screen(
    socket: &Path,
    pane: PaneId,
    mut cond: ScreenWait,
    timeout: Option<Duration>,
) {
    let deadline = timeout.map(|t| Instant::now() + t);
    let mut stream = connect_handshake(socket).unwrap_or_else(|e| fail(e));
    loop {
        let screen = match roundtrip_with_deadline(
            &mut stream,
            &ClientMsg::CapturePane { pane, lines: None },
            deadline,
        ) {
            Ok(ServerMsg::CapturedText { text, .. }) => text,
            Ok(ServerMsg::Error { .. }) => {
                fail_code(7, format!("agent_gone: pane {} exited", pane.0))
            }
            Ok(other) => fail(format!("unexpected reply: {other:?}")),
            Err((code, msg)) => fail_code(code, msg),
        };
        let now = Instant::now();
        if cond.observe(&screen, now) {
            return;
        }
        if let Some(d) = deadline {
            if now >= d {
                fail_code(124, "timeout");
            }
            let sleep = SCREEN_POLL.min(d.saturating_duration_since(now));
            std::thread::sleep(sleep);
        } else {
            std::thread::sleep(SCREEN_POLL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sizes() {
        assert_eq!(parse_size("100x30"), Ok((100, 30)));
        assert_eq!(parse_size("80X24"), Ok((80, 24)));
        assert!(parse_size("100").is_err());
        assert!(parse_size("0x30").is_err());
        assert!(parse_size("ax30").is_err());
        assert!(parse_size("100x70000").is_err());
    }

    #[test]
    fn screen_wait_matches_substring_immediately_without_stable() {
        let t0 = Instant::now();
        let mut w = ScreenWait::new(Some("ready".into()), None);
        assert!(!w.observe("loading", t0));
        assert!(w.observe("app ready >", t0 + Duration::from_millis(50)));
    }

    #[test]
    fn screen_wait_requires_unchanged_screen_for_stable_window() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut w = ScreenWait::new(Some("ok".into()), Some(ms(100)));
        assert!(!w.observe("ok 1", t0));
        assert!(!w.observe("ok 2", t0 + ms(60)));
        // Unchanged since t0+60, but only 90 ms so far.
        assert!(!w.observe("ok 2", t0 + ms(150)));
        assert!(w.observe("ok 2", t0 + ms(160)));
    }

    #[test]
    fn screen_wait_stable_alone_waits_for_quiet_screen() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut w = ScreenWait::new(None, Some(ms(100)));
        assert!(!w.observe("a", t0));
        assert!(w.observe("a", t0 + ms(100)));
    }
}
