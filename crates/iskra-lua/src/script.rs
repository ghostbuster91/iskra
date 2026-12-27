//! Standalone Lua script runner for `iskra do` (`iskra do script.lua` / `iskra do -e ...`).
//!
//! Runs the script in the same sandboxed Lua 5.4 environment and shares the exact same `iskra`
//! module, `Pane`/`Tab` handles, and request builders as `config.lua` actions (`runtime.rs`).
//! Each yielding `iskra.*` call is answered synchronously by a [`ScriptHost`] (the CLI's Unix
//! socket client).

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use iskra_config::open::ResolvedTarget;
use iskra_proto::{WireEvent, WireReply, WireRequest, WireUiPromptKind, WireUiPromptResult};

use crate::runtime::{
    EventSub, HostRequest, LuaRuntime, OpenReport, OpenRequest, OpenerContext, OpenerOutcome,
    Resume, Step, TaskId, WaitOutcome, WaitRequest, WindowCommand,
};
use crate::sandbox::{Shared, describe, new_state};

/// Environment inherited from `ISKRA_SESSION` / `ISKRA_TAB` / `ISKRA_PANE` for `iskra do`.
#[derive(Debug, Clone, Default)]
pub struct ScriptEnv {
    pub session: Option<String>,
    pub tab: Option<u64>,
    pub pane: Option<u64>,
}

/// Synchronous transport backing `iskra do` scripts and `iskra open`'s Lua openers
/// (implemented by `iskra-cli` over the daemon's Unix socket, or by a mock in unit tests).
pub trait ScriptHost {
    fn request(&mut self, request: WireRequest) -> Result<WireReply, String>;
    fn prompt(&mut self, prompt: WireUiPromptKind) -> Result<WireUiPromptResult, String>;
    fn wait(&mut self, wait: WaitRequest) -> Result<WaitOutcome, String>;
    fn open_events(&mut self, sub: EventSub) -> Result<u64, String>;
    fn next_event(&mut self, sub_id: u64) -> Result<Option<WireEvent>, String>;
    /// The script is done with a stream, which may have ended by itself.
    fn close_events(&mut self, sub_id: u64);
    /// `iskra.open(...)`: route a target through `[open]`.
    fn open(&mut self, req: OpenRequest) -> Result<OpenReport, String>;
    /// What a config's Lua asked of a window there is not (`iskra.window.*` in an opener run by
    /// `iskra open`): a toast is written to `stderr`, anything else is said to be skipped.
    fn window_command(&mut self, command: WindowCommand) {
        match command {
            WindowCommand::Toast { title, body, .. } if body.is_empty() => {
                eprintln!("iskra: {title}");
            }
            WindowCommand::Toast { title, body, .. } => eprintln!("iskra: {title}: {body}"),
            other => eprintln!("iskra: no window to carry out {other:?}"),
        }
    }
}

/// Run `task`, started at `step`, to its end, answering each wait with `host`. The runtime is
/// borrowed only while Lua runs, so `host` may start other runs on it (an opener that calls
/// `iskra.open`). `Some` with an opener's decision, `None` when anything else finished.
pub fn drive(
    runtime: &RefCell<LuaRuntime>,
    task: TaskId,
    mut step: Step,
    host: &mut dyn ScriptHost,
) -> Result<Option<OpenerOutcome>, String> {
    loop {
        let commands = runtime.borrow_mut().take_commands();
        for command in commands {
            host.window_command(command);
        }
        let request = match step {
            Step::Finished => return Ok(None),
            Step::Opened(outcome) => return Ok(Some(outcome)),
            Step::Failed(msg) => return Err(msg),
            Step::Waiting(request) => request,
        };
        let failed = |message| Resume::Reply(WireReply::Error { message });
        let resume = match request {
            HostRequest::Server(request) => Resume::Reply(
                host.request(request)
                    .unwrap_or_else(|message| WireReply::Error { message }),
            ),
            HostRequest::Prompt(prompt) => host.prompt(prompt).map_or_else(failed, Resume::Prompt),
            HostRequest::Wait(wait) => host.wait(wait).map_or_else(failed, Resume::Wait),
            HostRequest::OpenEvents(sub) => {
                host.open_events(sub).map_or_else(failed, Resume::EventSub)
            }
            HostRequest::NextEvent { sub_id } => {
                host.next_event(sub_id).map_or_else(failed, Resume::Event)
            }
            HostRequest::CloseEvents { sub_id } => {
                host.close_events(sub_id);
                Resume::Reply(WireReply::Ok)
            }
            HostRequest::Open(req) => host.open(req).map_or_else(failed, Resume::Opened),
        };
        step = runtime.borrow_mut().resume(task, resume);
    }
}

/// Run the opener `name` of a config's `runtime` for `target` to its decision, synchronously.
pub fn run_opener(
    runtime: &RefCell<LuaRuntime>,
    task: TaskId,
    name: &str,
    target: &ResolvedTarget,
    ctx: &OpenerContext,
    host: &mut dyn ScriptHost,
) -> Result<OpenerOutcome, String> {
    let step = runtime.borrow_mut().start_opener(task, name, target, ctx);
    match drive(runtime, task, step, host)? {
        Some(outcome) => Ok(outcome),
        None => Ok(OpenerOutcome::Handled(None)),
    }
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

    let runtime = RefCell::new(LuaRuntime::new(lua, shared));
    let task = TaskId(1);
    let step = runtime.borrow_mut().start_script(task, source, chunk_name);
    drive(&runtime, task, step, host).map(|_| ())
}
