//! Standalone Lua script runner for `iskra do` (`iskra do script.lua` / `iskra do -e ...`).
//!
//! Runs the script in the same sandboxed Lua 5.4 environment and shares the exact same `iskra`
//! module, `Pane`/`Tab` handles, and request builders as `config.lua` actions (`runtime.rs`).
//! Each yielding `iskra.*` call is answered synchronously by a [`ScriptHost`] (the CLI's Unix
//! socket client).

use std::path::Path;
use std::rc::Rc;

use iskra_proto::{WireEvent, WireReply, WireRequest, WireUiPromptKind, WireUiPromptResult};

use crate::runtime::{
    EventSub, HostRequest, LuaRuntime, Resume, Step, TaskId, WaitOutcome, WaitRequest,
};
use crate::sandbox::{Shared, describe, new_state};

/// Environment inherited from `ISKRA_SESSION` / `ISKRA_TAB` / `ISKRA_PANE` for `iskra do`.
#[derive(Debug, Clone, Default)]
pub struct ScriptEnv {
    pub session: Option<String>,
    pub tab: Option<u64>,
    pub pane: Option<u64>,
}

/// Synchronous transport backing `iskra do` scripts (implemented by `iskra-cli` over the daemon's
/// Unix socket, or by a mock in unit tests).
pub trait ScriptHost {
    fn request(&mut self, request: WireRequest) -> Result<WireReply, String>;
    fn prompt(&mut self, prompt: WireUiPromptKind) -> Result<WireUiPromptResult, String>;
    fn wait(&mut self, wait: WaitRequest) -> Result<WaitOutcome, String>;
    fn open_events(&mut self, sub: EventSub) -> Result<u64, String>;
    fn next_event(&mut self, sub_id: u64) -> Result<Option<WireEvent>, String>;
}

/// Run a standalone Lua script (`iskra do`) synchronously against `host`.
///
/// `dir` is the directory `require` searches (and `iskra.config_dir`); `args` populates Lua's
/// global `arg` table (`arg[0] = chunk_name`, `arg[1..n] = args`).
pub fn run_script(
    source: &[u8],
    chunk_name: &str,
    dir: &Path,
    args: &[String],
    env: ScriptEnv,
    host: &mut dyn ScriptHost,
) -> Result<(), String> {
    let shared = Rc::new(Shared::new_script(env.session.clone()));
    let lua =
        new_state(dir, None, &shared).map_err(|e| format!("cannot start Lua: {}", describe(&e)))?;

    // Expose `arg` (standard Lua CLI convention: `arg[0]` is script name, `arg[1..]` are args).
    (|| -> mlua::Result<()> {
        let arg_tbl = lua.create_table()?;
        arg_tbl.set(0, chunk_name)?;
        for (i, a) in args.iter().enumerate() {
            arg_tbl.set(i + 1, a.as_str())?;
        }
        lua.globals().set("arg", arg_tbl)?;

        // Expose inherited `ISKRA_*` context on `require("iskra")`.
        let require: mlua::Function = lua.globals().get("require")?;
        let iskra: mlua::Table = require.call("iskra")?;
        if let Some(session) = &env.session {
            iskra.set("session", session.as_str())?;
        }
        if let Some(tab) = env.tab {
            iskra.set("tab", tab)?;
        }
        if let Some(pane) = env.pane {
            iskra.set("pane_id", pane)?;
        }
        Ok(())
    })()
    .map_err(|e| format!("cannot initialize script environment: {}", describe(&e)))?;

    let mut runtime = LuaRuntime::new(lua, shared);
    let task = TaskId(1);
    let mut step = runtime.start_script(task, source, chunk_name);
    loop {
        match step {
            Step::Finished => return Ok(()),
            Step::Failed(msg) => return Err(msg),
            Step::Waiting(req) => {
                let resume = match req {
                    HostRequest::Server(request) => match host.request(request) {
                        Ok(reply) => Resume::Reply(reply),
                        Err(message) => Resume::Reply(WireReply::Error { message }),
                    },
                    HostRequest::Prompt(prompt) => match host.prompt(prompt) {
                        Ok(result) => Resume::Prompt(result),
                        Err(message) => Resume::Reply(WireReply::Error { message }),
                    },
                    HostRequest::Wait(wait) => match host.wait(wait) {
                        Ok(outcome) => Resume::Wait(outcome),
                        Err(message) => Resume::Reply(WireReply::Error { message }),
                    },
                    HostRequest::OpenEvents(sub) => match host.open_events(sub) {
                        Ok(id) => Resume::EventSub(id),
                        Err(message) => Resume::Reply(WireReply::Error { message }),
                    },
                    HostRequest::NextEvent { sub_id } => match host.next_event(sub_id) {
                        Ok(ev) => Resume::Event(ev),
                        Err(message) => Resume::Reply(WireReply::Error { message }),
                    },
                };
                step = runtime.resume(task, resume);
            }
        }
    }
}
