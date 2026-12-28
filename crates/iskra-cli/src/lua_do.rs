//! `iskra do` — run standalone Lua scripts against the live `iskra-server` using the exact same
//! `iskra` Lua API as `config.lua` actions (`iskra-lua`).

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Instant;

use iskra_config::default_config_dir;
use iskra_lua::{
    EventSub, OpenReport, OpenRequest, ScriptEnv, ScriptHost, WaitOutcome, WaitRequest, run_script,
};
use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
use iskra_proto::{
    ClientMsg, RequestId, ServerMsg, WireEvent, WireReply, WireRequest, WireUiPromptKind,
    WireUiPromptResult,
};

use crate::{connect_handshake, env_pane, env_session, env_tab};

const DO_USAGE: &str = "usage: iskra do (<script.lua> | -e <code>) [-- <args...>]";
const MAX_EVENT_SUBS: usize = 16;

struct EventStream {
    stream: UnixStream,
    deadline: Option<Instant>,
}

/// Synchronous Unix-socket transport backing [`run_script`].
pub(crate) struct SocketScriptHost {
    socket: PathBuf,
    default_session: Option<String>,
    rpc_stream: Option<UnixStream>,
    next_req_id: u64,
    next_sub_id: u64,
    event_subs: HashMap<u64, EventStream>,
}

impl SocketScriptHost {
    pub(crate) fn new(socket: PathBuf, default_session: Option<String>) -> Self {
        Self {
            socket,
            default_session,
            rpc_stream: None,
            next_req_id: 1,
            next_sub_id: 1,
            event_subs: HashMap::new(),
        }
    }

    fn rpc_stream(&mut self) -> Result<&mut UnixStream, String> {
        if self.rpc_stream.is_none() {
            self.rpc_stream = Some(connect_handshake(&self.socket)?);
        }
        self.rpc_stream
            .as_mut()
            .ok_or_else(|| "cannot connect to iskra-server".to_string())
    }
}

impl ScriptHost for SocketScriptHost {
    fn open(&mut self, req: OpenRequest) -> Result<OpenReport, String> {
        ScriptHost::open(
            &mut crate::open::Opener::from_user_config(&self.socket)?,
            req,
        )
    }

    fn request(&mut self, request: WireRequest) -> Result<WireReply, String> {
        let id = RequestId(self.next_req_id);
        self.next_req_id += 1;
        let msg = ClientMsg::Request { id, request };
        let stream = self.rpc_stream()?;
        if let Err(e) = write_frame_blocking(stream, &msg) {
            self.rpc_stream = None;
            return Err(e.to_string());
        }
        loop {
            match read_frame_blocking::<_, ServerMsg>(stream) {
                Ok(Some(ServerMsg::Reply { id: rid, reply })) if rid == id => return Ok(reply),
                Ok(Some(ServerMsg::Error { message })) => {
                    return Ok(WireReply::Error { message });
                }
                Ok(Some(_)) => {}
                Ok(None) => {
                    self.rpc_stream = None;
                    return Err("server closed connection".to_string());
                }
                Err(e) => {
                    self.rpc_stream = None;
                    return Err(e.to_string());
                }
            }
        }
    }

    fn prompt(&mut self, prompt: WireUiPromptKind) -> Result<WireUiPromptResult, String> {
        let mut stream = connect_handshake(&self.socket)?;
        write_frame_blocking(
            &mut stream,
            &ClientMsg::RequestUiPrompt {
                session: self.default_session.clone(),
                prompt,
            },
        )
        .map_err(|e| e.to_string())?;
        loop {
            match read_frame_blocking::<_, ServerMsg>(&mut stream).map_err(|e| e.to_string())? {
                Some(ServerMsg::UiPromptResponse { result, .. }) => return Ok(result),
                Some(ServerMsg::Error { message }) => return Err(message),
                Some(_) => {}
                None => return Err("server closed connection".to_string()),
            }
        }
    }

    fn wait(&mut self, wait: WaitRequest) -> Result<WaitOutcome, String> {
        let mut stream = connect_handshake(&self.socket)?;
        if let Some(dur) = wait.timeout {
            stream
                .set_read_timeout(Some(dur))
                .map_err(|e| e.to_string())?;
        }
        write_frame_blocking(
            &mut stream,
            &ClientMsg::WaitForStatus {
                targets: wait.targets,
                states: wait.states,
                stalled: wait.stalled,
                any: wait.any,
                newer_than_ms: None,
            },
        )
        .map_err(|e| e.to_string())?;
        loop {
            match read_frame_blocking::<_, ServerMsg>(&mut stream) {
                Ok(Some(ServerMsg::WaitResult { matched, gone })) => {
                    return Ok(WaitOutcome::Matched { matched, gone });
                }
                Ok(Some(ServerMsg::Error { message })) => return Err(message),
                Ok(Some(_)) => {}
                Ok(None) => return Err("server closed connection".to_string()),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(WaitOutcome::TimedOut);
                }
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    fn open_events(&mut self, sub: EventSub) -> Result<u64, String> {
        if self.event_subs.len() >= MAX_EVENT_SUBS {
            return Err(format!(
                "too many concurrent iskra.events() streams (max {MAX_EVENT_SUBS})"
            ));
        }
        let mut stream = connect_handshake(&self.socket)?;
        write_frame_blocking(
            &mut stream,
            &ClientMsg::SubscribeEvents {
                enabled: true,
                session: sub.session,
                filters: sub.filters,
            },
        )
        .map_err(|e| e.to_string())?;
        match read_frame_blocking::<_, ServerMsg>(&mut stream).map_err(|e| e.to_string())? {
            Some(ServerMsg::Ok) => {}
            Some(ServerMsg::Error { message }) => return Err(message),
            other => return Err(format!("unexpected subscribe reply: {other:?}")),
        }
        let sub_id = self.next_sub_id;
        self.next_sub_id += 1;
        let deadline = sub.timeout.map(|d| Instant::now() + d);
        self.event_subs
            .insert(sub_id, EventStream { stream, deadline });
        Ok(sub_id)
    }

    fn close_events(&mut self, sub_id: u64) {
        self.event_subs.remove(&sub_id);
    }

    fn next_event(&mut self, sub_id: u64) -> Result<Option<WireEvent>, String> {
        let Some(es) = self.event_subs.get_mut(&sub_id) else {
            return Ok(None);
        };
        loop {
            if let Some(dl) = es.deadline {
                let now = Instant::now();
                if now >= dl {
                    self.event_subs.remove(&sub_id);
                    return Ok(None);
                }
                let _ = es
                    .stream
                    .set_read_timeout(Some(dl.saturating_duration_since(now)));
            }
            match read_frame_blocking::<_, ServerMsg>(&mut es.stream) {
                Ok(Some(ServerMsg::Event(ev))) => return Ok(Some(*ev)),
                Ok(Some(ServerMsg::Error { message })) => {
                    self.event_subs.remove(&sub_id);
                    return Err(message);
                }
                Ok(Some(_)) => {}
                // The daemon ended, or dropped a script that fell too far behind.
                Ok(None) => {
                    self.event_subs.remove(&sub_id);
                    return Err("server closed connection".to_string());
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    self.event_subs.remove(&sub_id);
                    return Ok(None);
                }
                Err(e) => {
                    self.event_subs.remove(&sub_id);
                    return Err(e.to_string());
                }
            }
        }
    }
}

fn env_from_process() -> ScriptEnv {
    ScriptEnv {
        session: env_session(),
        tab: env_tab().map(|t| t.0),
        pane: env_pane().map(|p| p.0),
    }
}

fn trailing_args(rest: &[String]) -> &[String] {
    if rest.first().map(String::as_str) == Some("--") {
        &rest[1..]
    } else {
        rest
    }
}

/// Entry point for `iskra do <script.lua> [-- args...]` and `iskra do -e <code> [-- args...]`.
pub(crate) fn run(socket: &Path, args: &[String]) -> Result<(), String> {
    let env = env_from_process();
    run_with_env(socket, args, env)
}

pub(crate) fn run_with_env(socket: &Path, args: &[String], env: ScriptEnv) -> Result<(), String> {
    let Some(first) = args.first().map(String::as_str) else {
        return Err(DO_USAGE.to_string());
    };
    if first == "-h" || first == "--help" {
        println!("{DO_USAGE}");
        return Ok(());
    }

    let (source, chunk_name, dir, script_args): (Vec<u8>, String, PathBuf, &[String]) =
        if first == "-e" || first == "--eval" {
            let code = args
                .get(1)
                .ok_or_else(|| format!("missing code after `{first}`\n{DO_USAGE}"))?;
            let dir = std::env::current_dir()
                .ok()
                .or_else(default_config_dir)
                .unwrap_or_else(|| PathBuf::from("."));
            (
                code.as_bytes().to_vec(),
                "eval".to_string(),
                dir,
                trailing_args(&args[2..]),
            )
        } else {
            let path = PathBuf::from(first);
            let source =
                std::fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            let dir = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."));
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| first.to_string());
            (source, name, dir, trailing_args(&args[1..]))
        };

    let mut host = SocketScriptHost::new(socket.to_path_buf(), env.session.clone());
    run_script(&source, &chunk_name, &dir, script_args, env, &mut host)
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskra_proto::{ClientMsg, ServerMsg};
    use iskra_server::testing::TestServer;

    fn temp_script(tag: &str, body: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("iskra-do-test-{}-{tag}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("script.lua");
        std::fs::write(&path, body).expect("write test script");
        path
    }

    fn create_session(server: &TestServer, name: &str) {
        drop(server.connect());
        let reply = crate::rpc(
            server.socket(),
            ClientMsg::NewSession {
                name: name.to_string(),
                cols: 80,
                rows: 24,
                cwd: None,
                command: Vec::new(),
                pinned: false,
                hidden: false,
            },
        )
        .expect("create session");
        assert!(matches!(reply, ServerMsg::PaneCreated { .. }), "{reply:?}");
    }

    #[test]
    fn iskra_do_creates_workspace_with_env_and_captures_output() {
        let server = TestServer::start();
        create_session(&server, "dev");

        let script = r#"
local iskra = require("iskra")
local tab = iskra.new_tab({ name = "agents" })
local right = tab.pane:split("horizontal", {
  env = { ROLE = "reviewer" },
})
right:send("echo ROLE=$ROLE-READY\n")

-- Poll capture via Lua until the shell prints our marker, for up to 20 s.
local found = false
for _ = 1, 400 do
  if right:capture():find("ROLE=reviewer-READY", 1, true) then
    found = true
    break
  end
  for _ in iskra.events({ timeout = 0.05 }) do
  end
end
assert(found, "expected ROLE=reviewer-READY in captured output")
"#;
        let path = temp_script("workspace", script);
        let env = ScriptEnv {
            session: Some("dev".to_string()),
            tab: None,
            pane: None,
        };
        run_with_env(server.socket(), &[path.to_string_lossy().into_owned()], env)
            .expect("iskra do workspace script");

        // Verify the tab and 2 panes actually exist on the live server.
        let ov = crate::rpc(server.socket(), ClientMsg::GetOverview).expect("overview");
        let ServerMsg::OverviewUpdate(sessions) = ov else {
            panic!("expected overview, got {ov:?}");
        };
        let dev = sessions
            .iter()
            .find(|s| s.name == "dev")
            .expect("dev session");
        let agents = dev
            .tabs
            .iter()
            .find(|t| t.name == "agents")
            .expect("agents tab");
        assert_eq!(agents.panes.len(), 2);
    }

    #[test]
    fn leaving_a_loop_over_events_closes_its_stream() {
        let server = TestServer::start();
        create_session(&server, "ev");
        let code = r#"
local iskra = require("iskra")
local tab = iskra.new_tab({ name = "a" })
for i = 1, 40 do
  local next, _, _, closing = iskra.events({ session = "ev", timeout = 5 })
  tab:rename("n" .. i)
  local seen = false
  local ran = pcall(function()
    for ev in next, nil, nil, closing do
      seen = true
      if i % 2 == 0 then error("stop") end
      break
    end
  end)
  assert(seen and ran == (i % 2 == 1))
end
"#;
        let env = ScriptEnv {
            session: Some("ev".to_string()),
            ..ScriptEnv::default()
        };
        run_with_env(server.socket(), &["-e".to_string(), code.to_string()], env)
            .expect("40 streams in turn");
    }

    #[test]
    fn a_stream_the_daemon_closes_is_an_error_and_a_timeout_is_not() {
        let server = TestServer::start();
        create_session(&server, "ev");
        let run = |timeout: &str| {
            let code = format!(
                "local iskra = require('iskra')\n\
                 local events = iskra.events({{ timeout = {timeout} }})\n\
                 iskra.new_tab({{ name = 'listening' }})\n\
                 for _ in events do end"
            );
            let socket = server.socket().to_path_buf();
            let env = ScriptEnv {
                session: Some("ev".to_string()),
                ..ScriptEnv::default()
            };
            std::thread::spawn(move || run_with_env(&socket, &["-e".to_string(), code], env))
        };
        run("0.2").join().unwrap().expect("the time is over");

        let script = run("60");
        iskra_server::testing::wait_until("the script to listen", || {
            let reply = crate::rpc(server.socket(), ClientMsg::GetOverview).ok()?;
            let ServerMsg::OverviewUpdate(sessions) = reply else {
                return None;
            };
            let tabs = sessions.iter().flat_map(|s| &s.tabs);
            (tabs.filter(|t| t.name == "listening").count() == 2).then_some(())
        });
        server.stop();
        let err = script.join().unwrap().expect_err("the daemon is gone");
        assert!(format!("{err:?}").contains("server closed"), "{err:?}");
    }

    #[test]
    fn iskra_do_eval_passes_args_and_streams_events() {
        let server = TestServer::start();
        create_session(&server, "ev");

        let code = r#"
local iskra = require("iskra")
assert(arg[1] == "--branch", "arg[1]=" .. tostring(arg[1]))
assert(arg[2] == "feat/auth", "arg[2]=" .. tostring(arg[2]))
assert(iskra.session == "ev")

local iter = iskra.events({ filter = "pane.exited", session = "ev", timeout = 5 })
local tab = iskra.new_tab({ name = "short", cmd = { "sh", "-c", "exit 0" } })
local saw = false
for ev in iter do
  if ev.type == "pane.exited" and ev.pane == tab.pane.id then
    assert(ev.exit_code == 0, "exit_code=" .. tostring(ev.exit_code))
    saw = true
    break
  end
end
assert(saw, "expected pane.exited for short-lived pane")
"#;
        let env = ScriptEnv {
            session: Some("ev".to_string()),
            tab: None,
            pane: None,
        };
        run_with_env(
            server.socket(),
            &[
                "-e".to_string(),
                code.to_string(),
                "--".to_string(),
                "--branch".to_string(),
                "feat/auth".to_string(),
            ],
            env,
        )
        .expect("iskra do -e events + args");
    }

    #[test]
    fn iskra_do_wait_resolves_when_pane_reports_status() {
        let server = TestServer::start();
        create_session(&server, "wait-s");

        let code = r#"
local iskra = require("iskra")
local tab = iskra.new_tab({ name = "worker" })
tab.pane:send("printf '\\033]7501;state=done:app=claude-code\\033\\\\'\n")
local res = iskra.wait({ panes = { tab.pane }, states = { "done" }, timeout = 5 })
assert(not res.timed_out, "wait timed out")
assert(#res.matched == 1, "expected 1 match, got " .. tostring(#res.matched))
assert(res.matched[1].pane == tab.pane.id)
assert(res.matched[1].state == "done")
"#;
        let env = ScriptEnv {
            session: Some("wait-s".to_string()),
            tab: None,
            pane: None,
        };
        run_with_env(server.socket(), &["-e".to_string(), code.to_string()], env)
            .expect("iskra do -e wait");
    }

    #[test]
    fn iskra_do_reports_syntax_runtime_and_window_errors_cleanly() {
        let server = TestServer::start();

        let syn = run_with_env(
            server.socket(),
            &["-e".to_string(), "local x = (".to_string()],
            ScriptEnv::default(),
        )
        .expect_err("syntax error must fail");
        assert!(syn.contains("eval"), "unexpected syntax error: {syn}");

        let rt = run_with_env(
            server.socket(),
            &[
                "-e".to_string(),
                "local a = nil\nreturn a.field".to_string(),
            ],
            ScriptEnv::default(),
        )
        .expect_err("runtime error must fail");
        assert!(rt.contains("eval:2:"), "unexpected runtime error: {rt}");

        let win = run_with_env(
            server.socket(),
            &[
                "-e".to_string(),
                "require('iskra').window.set_chrome({ active_border = '#ffffff' })".to_string(),
            ],
            ScriptEnv::default(),
        )
        .expect_err("window.* must fail in iskra do");
        assert!(
            win.contains("iskra.window"),
            "unexpected window error: {win}"
        );
    }
}
