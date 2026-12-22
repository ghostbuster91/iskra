//! `iskra pane <state|set-state|clear-state|caps|call|serve>` — structured pane state and
//! proxied RPC methods for agents and external TUI integrations.

use std::collections::BTreeMap;
use std::io::{BufRead, Read, Write};
use std::net::Shutdown;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
use iskra_proto::pane_caps::{validate_cap_name, validate_trimmed};
use iskra_proto::{
    ClientMsg, PaneId, PaneRpcId, RequestId, ServerMsg, WirePaneCaps, WirePaneMethod,
    WirePaneRpcResult, WireReply, WireRequest,
};
use serde_json::{Map, Value, json};

use crate::{connect_handshake, env_pane, fail, fail_code, resolve_single_pane, rpc};

const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) const PANE_USAGE: &str = "Usage:\n  \
  iskra pane state [target] [key...] [--key K]... [--pane ID] [--json]\n  \
  iskra pane set-state [--pane ID] [--replace] [--stdin] [--json OBJECT] [--raw KEY VALUE]... [--delete KEY]... [KEY VALUE | KEY=VALUE...]\n  \
  iskra pane clear-state [--pane ID] [key...]\n  \
  iskra pane caps [target] [--all] [--json]\n  \
  iskra pane call <target> <method> [PARAMS_JSON] [--params JSON] [--stdin] [--timeout SEC] [--json]\n  \
  iskra pane serve [--pane ID] --method NAME[:DESC]... [--schema NAME=JSON]... [--exec CMD...]";

fn request_rpc(
    socket: &Path,
    request: WireRequest,
    timeout: Option<Duration>,
) -> Result<WireReply, (i32, String)> {
    let mut stream = connect_handshake(socket).map_err(|e| (1, e))?;
    if let Some(dur) = timeout {
        stream
            .set_read_timeout(Some(dur))
            .map_err(|e| (1, e.to_string()))?;
    }
    let id = RequestId(1);
    write_frame_blocking(&mut stream, &ClientMsg::Request { id, request })
        .map_err(|e| (1, e.to_string()))?;
    match read_frame_blocking::<_, ServerMsg>(&mut stream) {
        Ok(Some(ServerMsg::Reply { reply, .. })) => Ok(reply),
        Ok(Some(ServerMsg::Error { message })) => Err((1, message)),
        Ok(None) => Err((1, "server closed connection".to_string())),
        Ok(other) => Err((1, format!("unexpected response: {other:?}"))),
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

fn parse_pane_arg(socket: &Path, raw: &str) -> PaneId {
    let stripped = raw.strip_prefix('%').unwrap_or(raw);
    if let Ok(id) = stripped.parse::<u64>() {
        return PaneId(id);
    }
    resolve_target(socket, raw)
}

fn resolve_target(socket: &Path, raw: &str) -> PaneId {
    match rpc(socket, ClientMsg::GetOverview) {
        Ok(ServerMsg::OverviewUpdate(overview)) => match resolve_single_pane(&overview, raw) {
            Ok(pid) => pid,
            Err((code, msg)) => fail_code(code, msg),
        },
        Ok(ServerMsg::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected response: {other:?}")),
        Err(e) => fail(e),
    }
}

fn default_or_fail_pane(pane: Option<PaneId>, verb: &str) -> PaneId {
    pane.or_else(env_pane).unwrap_or_else(|| {
        fail(format!(
            "`iskra pane {verb}` requires a target pane or $ISKRA_PANE"
        ))
    })
}

/// `iskra pane <state|set-state|clear-state|caps|call|serve> ...`
pub(crate) fn run_pane(socket: &Path, args: &[String]) {
    match args.first().map(String::as_str) {
        Some("state") => run_state(socket, &args[1..]),
        Some("set-state") => run_set_state(socket, &args[1..]),
        Some("clear-state") => run_clear_state(socket, &args[1..]),
        Some("caps") | Some("methods") => run_caps(socket, &args[1..]),
        Some("call") => run_call(socket, &args[1..]),
        Some("serve") => run_serve(socket, &args[1..]),
        Some("-h") | Some("--help") | None => {
            println!("{PANE_USAGE}");
        }
        Some(other) => fail(format!(
            "unknown `iskra pane` subcommand `{other}`\n{PANE_USAGE}"
        )),
    }
}

fn state_object_value(caps: &WirePaneCaps) -> Value {
    let mut map = Map::with_capacity(caps.state.len());
    for e in &caps.state {
        let val = serde_json::from_str(&e.value_json).unwrap_or(Value::Null);
        map.insert(e.key.clone(), val);
    }
    Value::Object(map)
}

fn methods_array_value(caps: &WirePaneCaps) -> Value {
    Value::Array(
        caps.methods
            .iter()
            .map(|m| {
                let schema = m
                    .params_schema
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok());
                json!({
                    "name": m.name,
                    "description": m.description,
                    "params_schema": schema,
                })
            })
            .collect(),
    )
}

/// `iskra pane state [target] [key...] [--key K]... [--pane ID] [--json]`
fn run_state(socket: &Path, args: &[String]) {
    let mut explicit_pane: Option<PaneId> = None;
    let mut target: Option<String> = None;
    let mut keys: Vec<String> = Vec::new();
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "Usage: iskra pane state [target] [key...] [--key K]... [--pane ID] [--json]"
                );
                return;
            }
            "--pane" => {
                i += 1;
                let raw = args
                    .get(i)
                    .unwrap_or_else(|| fail("--pane requires a pane target"));
                explicit_pane = Some(parse_pane_arg(socket, raw));
            }
            "--key" | "-k" => {
                i += 1;
                let k = args
                    .get(i)
                    .unwrap_or_else(|| fail("--key requires a state key"));
                keys.push(k.clone());
            }
            "--json" => as_json = true,
            other if other.starts_with('-') => {
                fail(format!("unknown flag `{other}` for `iskra pane state`"));
            }
            pos => {
                if explicit_pane.is_none() && target.is_none() {
                    target = Some(pos.to_string());
                } else {
                    keys.push(pos.to_string());
                }
            }
        }
        i += 1;
    }

    let pane = if let Some(p) = explicit_pane {
        p
    } else if let Some(t) = target {
        resolve_target(socket, &t)
    } else {
        default_or_fail_pane(None, "state")
    };

    for k in &keys {
        if let Err(e) = validate_cap_name("state key", k) {
            fail(e);
        }
    }

    let caps = match request_rpc(
        socket,
        WireRequest::GetPaneCaps {
            pane,
            state_keys: keys.clone(),
        },
        None,
    ) {
        Ok(WireReply::PaneCaps(caps)) => caps,
        Ok(WireReply::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected response: {other:?}")),
        Err((code, msg)) => fail_code(code, msg),
    };

    if as_json {
        println!(
            "{}",
            json!({
                "pane": caps.pane.0,
                "state": state_object_value(&caps),
            })
        );
        return;
    }

    if keys.len() == 1 {
        let wanted = &keys[0];
        let Some(entry) = caps.state.iter().find(|e| e.key == *wanted) else {
            fail(format!("state key `{wanted}` not set on pane {}", pane.0));
        };
        if let Ok(Value::String(s)) = serde_json::from_str::<Value>(&entry.value_json) {
            println!("{s}");
        } else {
            println!("{}", entry.value_json);
        }
        return;
    }

    if caps.state.is_empty() {
        println!("No structured state on pane {}.", pane.0);
        return;
    }
    for entry in &caps.state {
        println!("{}\t{}", entry.key, entry.value_json);
    }
}

fn parse_state_object_entries(raw_json: &str) -> Result<Vec<(String, Option<String>)>, String> {
    let parsed: Value = serde_json::from_str(raw_json).map_err(|e| e.to_string())?;
    let Some(obj) = parsed.as_object() else {
        return Err("expected a top-level JSON object for pane state".to_string());
    };
    let mut out = Vec::with_capacity(obj.len());
    for (k, v) in obj {
        validate_cap_name("state key", k)?;
        let encoded = serde_json::to_string(v).map_err(|e| e.to_string())?;
        out.push((k.clone(), Some(encoded)));
    }
    Ok(out)
}

/// `iskra pane set-state [--pane ID] [--replace] [--stdin] [--json OBJECT] [--raw KEY VALUE]... [--delete KEY]... [KEY VALUE | KEY=VALUE...]`
fn run_set_state(socket: &Path, args: &[String]) {
    let mut pane: Option<PaneId> = None;
    let mut replace = false;
    let mut read_stdin = false;
    let mut json_objects: Vec<String> = Vec::new();
    let mut entries: Vec<(String, Option<String>)> = Vec::new();
    let mut positionals: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "Usage: iskra pane set-state [--pane ID] [--replace] [--stdin] [--json OBJECT] [--raw KEY VALUE]... [--delete KEY]... [KEY VALUE | KEY=VALUE...]"
                );
                return;
            }
            "--pane" => {
                i += 1;
                let raw = args
                    .get(i)
                    .unwrap_or_else(|| fail("--pane requires a pane target"));
                pane = Some(parse_pane_arg(socket, raw));
            }
            "--replace" => replace = true,
            "--stdin" => read_stdin = true,
            "--json" => {
                i += 1;
                let raw = args
                    .get(i)
                    .unwrap_or_else(|| fail("--json requires a JSON object"));
                json_objects.push(raw.clone());
            }
            "--raw" | "-r" => {
                i += 1;
                let k = args
                    .get(i)
                    .unwrap_or_else(|| fail("--raw requires KEY and JSON VALUE"))
                    .clone();
                i += 1;
                let v = args
                    .get(i)
                    .unwrap_or_else(|| fail("--raw requires KEY and JSON VALUE"))
                    .clone();
                if let Err(e) = validate_cap_name("state key", &k) {
                    fail(e);
                }
                let trimmed = validate_trimmed(&v)
                    .unwrap_or_else(|e| fail(format!("invalid JSON for `{k}`: {e}")))
                    .to_string();
                entries.push((k, Some(trimmed)));
            }
            "--delete" | "-d" => {
                i += 1;
                let k = args
                    .get(i)
                    .unwrap_or_else(|| fail("--delete requires a state key"))
                    .clone();
                if let Err(e) = validate_cap_name("state key", &k) {
                    fail(e);
                }
                entries.push((k, None));
            }
            other if other.starts_with('-') => {
                fail(format!("unknown flag `{other}` for `iskra pane set-state`"));
            }
            pos => positionals.push(pos.to_string()),
        }
        i += 1;
    }

    if read_stdin {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .unwrap_or_else(|e| fail(format!("failed reading stdin: {e}")));
        let parsed = parse_state_object_entries(&buf).unwrap_or_else(|e| fail(e));
        entries.extend(parsed);
    }

    for raw in json_objects {
        let parsed = parse_state_object_entries(&raw).unwrap_or_else(|e| fail(e));
        entries.extend(parsed);
    }

    if positionals.len() == 2 && !positionals[0].contains('=') {
        let k = &positionals[0];
        if let Err(e) = validate_cap_name("state key", k) {
            fail(e);
        }
        entries.push((k.clone(), Some(json!(&positionals[1]).to_string())));
    } else if !positionals.is_empty() {
        for tok in &positionals {
            let Some((k, v)) = tok.split_once('=') else {
                fail(format!("expected `KEY VALUE` or `KEY=VALUE`, got `{tok}`"));
            };
            if let Err(e) = validate_cap_name("state key", k) {
                fail(e);
            }
            entries.push((k.to_string(), Some(json!(v).to_string())));
        }
    }

    if entries.is_empty() && !replace {
        fail(
            "`iskra pane set-state` requires at least one key/value, --json, --stdin, --delete, or --replace",
        );
    }

    let pane = default_or_fail_pane(pane, "set-state");
    match request_rpc(
        socket,
        WireRequest::SetPaneState {
            pane,
            entries,
            replace,
        },
        None,
    ) {
        Ok(WireReply::Ok) => {}
        Ok(WireReply::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected response: {other:?}")),
        Err((code, msg)) => fail_code(code, msg),
    }
}

/// `iskra pane clear-state [--pane ID] [key...]`
fn run_clear_state(socket: &Path, args: &[String]) {
    let mut pane: Option<PaneId> = None;
    let mut keys: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("Usage: iskra pane clear-state [--pane ID] [key...]");
                return;
            }
            "--pane" => {
                i += 1;
                let raw = args
                    .get(i)
                    .unwrap_or_else(|| fail("--pane requires a pane target"));
                pane = Some(parse_pane_arg(socket, raw));
            }
            other if other.starts_with('-') => {
                fail(format!(
                    "unknown flag `{other}` for `iskra pane clear-state`"
                ));
            }
            pos => {
                if let Err(e) = validate_cap_name("state key", pos) {
                    fail(e);
                }
                keys.push(pos.to_string());
            }
        }
        i += 1;
    }

    let pane = default_or_fail_pane(pane, "clear-state");
    let (entries, replace) = if keys.is_empty() {
        (Vec::new(), true)
    } else {
        (keys.into_iter().map(|k| (k, None)).collect(), false)
    };
    match request_rpc(
        socket,
        WireRequest::SetPaneState {
            pane,
            entries,
            replace,
        },
        None,
    ) {
        Ok(WireReply::Ok) => {}
        Ok(WireReply::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected response: {other:?}")),
        Err((code, msg)) => fail_code(code, msg),
    }
}

/// `iskra pane caps [target] [--all] [--json]`
fn run_caps(socket: &Path, args: &[String]) {
    let mut target: Option<String> = None;
    let mut all = false;
    let mut as_json = false;

    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("Usage: iskra pane caps [target] [--all] [--json]");
                return;
            }
            "--all" => all = true,
            "--json" => as_json = true,
            other if other.starts_with('-') => {
                fail(format!("unknown flag `{other}` for `iskra pane caps`"));
            }
            pos => {
                if target.is_none() {
                    target = Some(pos.to_string());
                } else {
                    fail(format!("unexpected argument `{pos}` for `iskra pane caps`"));
                }
            }
        }
    }

    if all {
        let overview = match rpc(socket, ClientMsg::GetOverview) {
            Ok(ServerMsg::OverviewUpdate(ov)) => ov,
            Ok(ServerMsg::Error { message }) => fail(message),
            Ok(other) => fail(format!("unexpected response: {other:?}")),
            Err(e) => fail(e),
        };
        let mut rows = Vec::new();
        for s in &overview {
            for t in &s.tabs {
                for p in &t.panes {
                    if !p.state_keys.is_empty() || !p.rpc_methods.is_empty() {
                        rows.push((&s.name, t.name.as_str(), p));
                    }
                }
            }
            if let Some(ref p) = s.floating
                && (!p.state_keys.is_empty() || !p.rpc_methods.is_empty())
            {
                rows.push((&s.name, "floating", p));
            }
        }
        if as_json {
            let items: Vec<Value> = rows
                .iter()
                .map(|(sess, tab, p)| {
                    json!({
                        "session": sess,
                        "tab": tab,
                        "pane": p.id.0,
                        "state_keys": p.state_keys,
                        "methods": p.rpc_methods,
                    })
                })
                .collect();
            println!("{}", Value::Array(items));
            return;
        }
        if rows.is_empty() {
            println!("No panes expose structured state or RPC methods.");
            return;
        }
        println!(
            "{:<18} {:<6} {:<24} STATE KEYS",
            "SESSION:TAB", "PANE", "METHODS"
        );
        for (sess, tab, p) in rows {
            let loc = format!("{sess}:{tab}");
            let methods = if p.rpc_methods.is_empty() {
                "-".to_string()
            } else {
                p.rpc_methods.join(",")
            };
            let keys = if p.state_keys.is_empty() {
                "-".to_string()
            } else {
                p.state_keys.join(",")
            };
            println!("{:<18} {:<6} {:<24} {}", loc, p.id.0, methods, keys);
        }
        return;
    }

    let pane = if let Some(t) = target {
        resolve_target(socket, &t)
    } else {
        default_or_fail_pane(None, "caps")
    };

    let caps = match request_rpc(
        socket,
        WireRequest::GetPaneCaps {
            pane,
            state_keys: Vec::new(),
        },
        None,
    ) {
        Ok(WireReply::PaneCaps(caps)) => caps,
        Ok(WireReply::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected response: {other:?}")),
        Err((code, msg)) => fail_code(code, msg),
    };

    if as_json {
        println!(
            "{}",
            json!({
                "pane": caps.pane.0,
                "methods": methods_array_value(&caps),
                "state": state_object_value(&caps),
            })
        );
        return;
    }

    println!("pane {}", caps.pane.0);
    if caps.methods.is_empty() && caps.state.is_empty() {
        println!("  (no registered methods or structured state)");
        return;
    }
    if !caps.methods.is_empty() {
        println!("methods:");
        for m in &caps.methods {
            match (&m.description, &m.params_schema) {
                (Some(d), Some(s)) => println!("  {}\t{d}\tparams={s}", m.name),
                (Some(d), None) => println!("  {}\t{d}", m.name),
                (None, Some(s)) => println!("  {}\tparams={s}", m.name),
                (None, None) => println!("  {}", m.name),
            }
        }
    }
    if !caps.state.is_empty() {
        println!("state:");
        for s in &caps.state {
            println!("  {}\t{}", s.key, s.value_json);
        }
    }
}

/// `iskra pane call <target> <method> [PARAMS_JSON] [--params JSON] [--stdin] [--timeout SEC] [--json]`
fn run_call(socket: &Path, args: &[String]) {
    let mut target: Option<String> = None;
    let mut method: Option<String> = None;
    let mut params_json: Option<String> = None;
    let mut read_stdin = false;
    let mut timeout: Option<Duration> = Some(DEFAULT_CALL_TIMEOUT);
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "Usage: iskra pane call <target> <method> [PARAMS_JSON] [--params JSON] [--stdin] [--timeout SEC] [--json]"
                );
                return;
            }
            "--params" | "-p" => {
                i += 1;
                params_json = Some(
                    args.get(i)
                        .unwrap_or_else(|| fail("--params requires a JSON value"))
                        .clone(),
                );
            }
            "--stdin" => read_stdin = true,
            "--timeout" => {
                i += 1;
                let secs: f64 = args
                    .get(i)
                    .unwrap_or_else(|| fail("--timeout requires seconds"))
                    .parse()
                    .unwrap_or_else(|_| fail("invalid --timeout value"));
                if !secs.is_finite() || secs < 0.0 {
                    fail("--timeout must be >= 0");
                }
                timeout = if secs == 0.0 {
                    None
                } else {
                    Some(Duration::from_secs_f64(secs))
                };
            }
            "--json" => as_json = true,
            other if other.starts_with('-') => {
                fail(format!("unknown flag `{other}` for `iskra pane call`"));
            }
            pos => {
                if target.is_none() {
                    target = Some(pos.to_string());
                } else if method.is_none() {
                    method = Some(pos.to_string());
                } else if params_json.is_none() {
                    params_json = Some(pos.to_string());
                } else {
                    fail(format!("unexpected argument `{pos}` for `iskra pane call`"));
                }
            }
        }
        i += 1;
    }

    let target =
        target.unwrap_or_else(|| fail("usage: iskra pane call <target> <method> [PARAMS_JSON]"));
    let method =
        method.unwrap_or_else(|| fail("usage: iskra pane call <target> <method> [PARAMS_JSON]"));
    if let Err(e) = validate_cap_name("method name", &method) {
        fail(e);
    }

    if read_stdin {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .unwrap_or_else(|e| fail(format!("failed reading stdin: {e}")));
        params_json = Some(buf);
    }

    let params_raw = params_json.unwrap_or_else(|| "{}".to_string());
    let params_json = validate_trimmed(&params_raw)
        .unwrap_or_else(|e| fail(format!("invalid params JSON: {e}")))
        .to_string();

    let pane = resolve_target(socket, &target);
    match request_rpc(
        socket,
        WireRequest::CallPaneMethod {
            pane,
            method: method.clone(),
            params_json,
        },
        timeout,
    ) {
        Ok(WireReply::PaneRpcResult(WirePaneRpcResult::Ok { result_json })) => {
            if as_json {
                let result_val = serde_json::from_str(&result_json).unwrap_or(Value::Null);
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "pane": pane.0,
                        "method": method,
                        "result": result_val,
                    })
                );
            } else {
                println!("{result_json}");
            }
        }
        Ok(WireReply::PaneRpcResult(WirePaneRpcResult::Error { code, message })) => {
            if as_json {
                println!(
                    "{}",
                    json!({
                        "ok": false,
                        "pane": pane.0,
                        "method": method,
                        "code": code,
                        "error": message,
                    })
                );
                std::process::exit(1);
            } else {
                fail(format!("rpc error ({code}): {message}"));
            }
        }
        Ok(WireReply::Error { message }) => {
            if as_json {
                println!(
                    "{}",
                    json!({
                        "ok": false,
                        "pane": pane.0,
                        "method": method,
                        "code": "rpc_error",
                        "error": message,
                    })
                );
                std::process::exit(1);
            } else {
                fail(message);
            }
        }
        Ok(other) => fail(format!("unexpected response: {other:?}")),
        Err((code, msg)) => fail_code(code, msg),
    }
}

fn parse_method_spec(raw: &str) -> Result<(String, Option<String>), String> {
    let (name, desc) = match raw.split_once(':') {
        Some((n, d)) => {
            let d = d.trim();
            (n.trim(), (!d.is_empty()).then(|| d.to_string()))
        }
        None => (raw.trim(), None),
    };
    validate_cap_name("method name", name)?;
    Ok((name.to_string(), desc))
}

/// Parse one JSON-lines control/response message sent by a stdio provider on `iskra pane serve`.
fn parse_serve_stdin_line(
    pane: PaneId,
    next_req_id: &mut u64,
    line: &str,
) -> Result<ClientMsg, String> {
    let val: Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
    let Some(obj) = val.as_object() else {
        return Err("expected a JSON object on stdin".to_string());
    };
    match obj.get("type").and_then(Value::as_str) {
        Some("set_state") => {
            let Some(state_obj) = obj.get("state").and_then(Value::as_object) else {
                return Err("`set_state` requires a `state` JSON object".to_string());
            };
            let replace = obj.get("replace").and_then(Value::as_bool).unwrap_or(false);
            let mut entries = Vec::with_capacity(state_obj.len());
            for (k, v) in state_obj {
                validate_cap_name("state key", k)?;
                let encoded = serde_json::to_string(v).map_err(|e| e.to_string())?;
                entries.push((k.clone(), Some(encoded)));
            }
            let id = RequestId(*next_req_id);
            *next_req_id = next_req_id.wrapping_add(1).max(1);
            Ok(ClientMsg::Request {
                id,
                request: WireRequest::SetPaneState {
                    pane,
                    entries,
                    replace,
                },
            })
        }
        Some("clear_state") => {
            let keys: Vec<String> = match obj.get("keys") {
                Some(v) => {
                    let Some(arr) = v.as_array() else {
                        return Err("`clear_state` `keys` must be an array of strings".to_string());
                    };
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        let Some(k) = item.as_str() else {
                            return Err("`clear_state` keys must be strings".to_string());
                        };
                        validate_cap_name("state key", k)?;
                        out.push(k.to_string());
                    }
                    out
                }
                None => Vec::new(),
            };
            let (entries, replace) = if keys.is_empty() {
                (Vec::new(), true)
            } else {
                (keys.into_iter().map(|k| (k, None)).collect(), false)
            };
            let id = RequestId(*next_req_id);
            *next_req_id = next_req_id.wrapping_add(1).max(1);
            Ok(ClientMsg::Request {
                id,
                request: WireRequest::SetPaneState {
                    pane,
                    entries,
                    replace,
                },
            })
        }
        Some(other) if other != "reply" => Err(format!("unknown stdin message type `{other}`")),
        _ => {
            let Some(rpc_id) = obj.get("id").and_then(Value::as_u64) else {
                return Err("RPC reply requires numeric `id`".to_string());
            };
            let result = if let Some(err_val) = obj.get("error") {
                let message = match err_val.as_str() {
                    Some(s) => s.to_string(),
                    None => serde_json::to_string(err_val).map_err(|e| e.to_string())?,
                };
                let code = obj
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("handler_error")
                    .to_string();
                WirePaneRpcResult::Error { code, message }
            } else {
                let result_json = match obj.get("result") {
                    Some(v) => serde_json::to_string(v).map_err(|e| e.to_string())?,
                    None => "null".to_string(),
                };
                WirePaneRpcResult::Ok { result_json }
            };
            Ok(ClientMsg::RespondPaneRpc {
                id: PaneRpcId(rpc_id),
                result,
            })
        }
    }
}

fn run_exec_handler(
    exec_cmd: &[String],
    id: PaneRpcId,
    pane: PaneId,
    method: &str,
    params_json: &str,
) -> WirePaneRpcResult {
    let mut cmd = Command::new(&exec_cmd[0]);
    if exec_cmd.len() > 1 {
        cmd.args(&exec_cmd[1..]);
    }
    cmd.arg(method)
        .env("ISKRA_RPC_METHOD", method)
        .env("ISKRA_RPC_PANE", pane.0.to_string())
        .env("ISKRA_RPC_ID", id.0.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return WirePaneRpcResult::Error {
                code: "exec_failed".to_string(),
                message: format!("failed to spawn `{}`: {e}", exec_cmd[0]),
            };
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(params_json.as_bytes());
    }
    let output = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => {
            return WirePaneRpcResult::Error {
                code: "exec_failed".to_string(),
                message: format!("failed waiting for `{}`: {e}", exec_cmd[0]),
            };
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let message = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("handler exited with {}", output.status)
        };
        return WirePaneRpcResult::Error {
            code: "handler_error".to_string(),
            message,
        };
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return WirePaneRpcResult::Ok {
            result_json: "null".to_string(),
        };
    }
    match validate_trimmed(trimmed) {
        Ok(valid) => WirePaneRpcResult::Ok {
            result_json: valid.to_string(),
        },
        Err(e) => WirePaneRpcResult::Error {
            code: "invalid_result".to_string(),
            message: format!("handler stdout is not valid JSON: {e}"),
        },
    }
}

/// `iskra pane serve [--pane ID] --method NAME[:DESC]... [--schema NAME=JSON]... [--exec CMD...]`
fn run_serve(socket: &Path, args: &[String]) {
    let mut pane: Option<PaneId> = None;
    let mut methods: Vec<(String, Option<String>)> = Vec::new();
    let mut schemas: BTreeMap<String, String> = BTreeMap::new();
    let mut exec_cmd: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "Usage: iskra pane serve [--pane ID] --method NAME[:DESC]... [--schema NAME=JSON]... [--exec CMD...]"
                );
                return;
            }
            "--pane" => {
                i += 1;
                let raw = args
                    .get(i)
                    .unwrap_or_else(|| fail("--pane requires a pane target"));
                pane = Some(parse_pane_arg(socket, raw));
            }
            "--method" | "-m" => {
                i += 1;
                let raw = args
                    .get(i)
                    .unwrap_or_else(|| fail("--method requires NAME[:DESC]"));
                let spec = parse_method_spec(raw).unwrap_or_else(|e| fail(e));
                methods.push(spec);
            }
            "--schema" => {
                i += 1;
                let raw = args
                    .get(i)
                    .unwrap_or_else(|| fail("--schema requires NAME=JSON"));
                let Some((name, schema_raw)) = raw.split_once('=') else {
                    fail(format!("--schema expects NAME=JSON, got `{raw}`"));
                };
                if let Err(e) = validate_cap_name("method name", name) {
                    fail(e);
                }
                let valid = validate_trimmed(schema_raw)
                    .unwrap_or_else(|e| fail(format!("invalid --schema JSON for `{name}`: {e}")))
                    .to_string();
                schemas.insert(name.to_string(), valid);
            }
            "--exec" => {
                exec_cmd.extend(args[i + 1..].iter().cloned());
                break;
            }
            other => {
                fail(format!("unknown argument `{other}` for `iskra pane serve`"));
            }
        }
        i += 1;
    }

    if methods.is_empty() {
        fail("`iskra pane serve` requires at least one --method");
    }

    let wire_methods: Vec<WirePaneMethod> = methods
        .into_iter()
        .map(|(name, description)| {
            let params_schema = schemas.remove(&name);
            WirePaneMethod {
                name,
                description,
                params_schema,
            }
        })
        .collect();
    if let Some((unknown, _)) = schemas.into_iter().next() {
        fail(format!(
            "--schema references method `{unknown}` that was not listed with --method"
        ));
    }

    let pane = default_or_fail_pane(pane, "serve");
    let mut stream = connect_handshake(socket).unwrap_or_else(|e| fail(e));
    write_frame_blocking(
        &mut stream,
        &ClientMsg::Request {
            id: RequestId(1),
            request: WireRequest::RegisterPaneMethods {
                pane,
                methods: wire_methods,
            },
        },
    )
    .unwrap_or_else(|e| fail(e.to_string()));

    match read_frame_blocking::<_, ServerMsg>(&mut stream).unwrap_or_else(|e| fail(e.to_string())) {
        Some(ServerMsg::Reply {
            reply: WireReply::Ok,
            ..
        }) => {}
        Some(ServerMsg::Reply {
            reply: WireReply::Error { message },
            ..
        }) => fail(message),
        Some(ServerMsg::Error { message }) => fail(message),
        other => fail(format!("unexpected registration reply: {other:?}")),
    }

    if !exec_cmd.is_empty() {
        loop {
            match read_frame_blocking::<_, ServerMsg>(&mut stream) {
                Ok(Some(ServerMsg::PaneRpcRequest {
                    id,
                    pane: target_pane,
                    method,
                    params_json,
                })) => {
                    let result =
                        run_exec_handler(&exec_cmd, id, target_pane, &method, &params_json);
                    if let Err(e) =
                        write_frame_blocking(&mut stream, &ClientMsg::RespondPaneRpc { id, result })
                    {
                        fail(e.to_string());
                    }
                }
                Ok(Some(ServerMsg::PaneRpcEnded { .. })) | Ok(None) => return,
                Ok(Some(_)) => {}
                Err(e) => fail(e.to_string()),
            }
        }
    }

    // JSON-lines stdio bridge mode:
    // stdout receives calls/cancels/ended from daemon; stdin sends replies and state updates.
    let mut write_stream = stream
        .try_clone()
        .unwrap_or_else(|e| fail(format!("failed to clone IPC stream: {e}")));
    let done = Arc::new(AtomicBool::new(false));
    let done_stdin = Arc::clone(&done);

    let stdin_thread = std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut next_req_id = 2u64;
        for line in stdin.lock().lines() {
            if done_stdin.load(Ordering::Relaxed) {
                break;
            }
            let Ok(line) = line else {
                break;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match parse_serve_stdin_line(pane, &mut next_req_id, trimmed) {
                Ok(msg) => {
                    if write_frame_blocking(&mut write_stream, &msg).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    eprintln!("iskra pane serve: ignoring invalid stdin line: {e}");
                }
            }
        }
        let _ = write_stream.shutdown(Shutdown::Both);
    });

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    loop {
        match read_frame_blocking::<_, ServerMsg>(&mut stream) {
            Ok(Some(ServerMsg::PaneRpcRequest {
                id,
                pane: target_pane,
                method,
                params_json,
            })) => {
                let params_val = serde_json::from_str(&params_json).unwrap_or(Value::Null);
                let line = format!(
                    "{}\n",
                    json!({
                        "type": "call",
                        "id": id.0,
                        "pane": target_pane.0,
                        "method": method,
                        "params": params_val,
                    })
                );
                if out.write_all(line.as_bytes()).is_err() || out.flush().is_err() {
                    break;
                }
            }
            Ok(Some(ServerMsg::PaneRpcCancel { id })) => {
                let line = format!("{}\n", json!({ "type": "cancel", "id": id.0 }));
                if out.write_all(line.as_bytes()).is_err() || out.flush().is_err() {
                    break;
                }
            }
            Ok(Some(ServerMsg::PaneRpcEnded { pane: ended_pane })) => {
                let line = format!("{}\n", json!({ "type": "ended", "pane": ended_pane.0 }));
                let _ = out.write_all(line.as_bytes());
                let _ = out.flush();
                break;
            }
            Ok(Some(ServerMsg::Reply {
                reply: WireReply::Error { message },
                ..
            })) => {
                eprintln!("iskra pane serve: server error: {message}");
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    done.store(true, Ordering::Relaxed);
    let _ = stream.shutdown(Shutdown::Both);
    // Avoid blocking forever if parent left stdin open after PaneRpcEnded.
    drop(stdin_thread);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_method_specs_and_state_objects() {
        assert_eq!(
            parse_method_spec("open:Open a file").unwrap(),
            ("open".to_string(), Some("Open a file".to_string()))
        );
        assert_eq!(
            parse_method_spec("selected_file").unwrap(),
            ("selected_file".to_string(), None)
        );
        assert!(parse_method_spec("-bad").is_err());

        let entries =
            parse_state_object_entries(r#"{"selected_file":"/a.rs","line":42,"dirty":true}"#)
                .unwrap();
        assert_eq!(
            entries,
            vec![
                ("dirty".to_string(), Some("true".to_string())),
                ("line".to_string(), Some("42".to_string())),
                ("selected_file".to_string(), Some("\"/a.rs\"".to_string())),
            ]
        );
        assert!(parse_state_object_entries("[1,2]").is_err());
    }

    #[test]
    fn parses_serve_stdin_replies_and_state_updates() {
        let mut req_id = 2;
        assert_eq!(
            parse_serve_stdin_line(PaneId(5), &mut req_id, r#"{"id":9,"result":{"ok":true}}"#)
                .unwrap(),
            ClientMsg::RespondPaneRpc {
                id: PaneRpcId(9),
                result: WirePaneRpcResult::Ok {
                    result_json: r#"{"ok":true}"#.to_string(),
                },
            }
        );
        assert_eq!(
            parse_serve_stdin_line(
                PaneId(5),
                &mut req_id,
                r#"{"id":10,"code":"not_found","error":"missing file"}"#
            )
            .unwrap(),
            ClientMsg::RespondPaneRpc {
                id: PaneRpcId(10),
                result: WirePaneRpcResult::Error {
                    code: "not_found".to_string(),
                    message: "missing file".to_string(),
                },
            }
        );
        assert_eq!(
            parse_serve_stdin_line(
                PaneId(5),
                &mut req_id,
                r#"{"type":"set_state","state":{"selected_file":"/src/main.rs"}}"#
            )
            .unwrap(),
            ClientMsg::Request {
                id: RequestId(2),
                request: WireRequest::SetPaneState {
                    pane: PaneId(5),
                    entries: vec![(
                        "selected_file".to_string(),
                        Some("\"/src/main.rs\"".to_string())
                    )],
                    replace: false,
                },
            }
        );
        assert_eq!(
            parse_serve_stdin_line(PaneId(5), &mut req_id, r#"{"type":"clear_state"}"#).unwrap(),
            ClientMsg::Request {
                id: RequestId(3),
                request: WireRequest::SetPaneState {
                    pane: PaneId(5),
                    entries: Vec::new(),
                    replace: true,
                },
            }
        );
    }
}
