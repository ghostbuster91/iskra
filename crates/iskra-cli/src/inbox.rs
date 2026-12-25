//! `iskra inbox`, `iskra ask-human`, and `iskra mail <send|ask|reply|list|read|dismiss>`.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
use iskra_proto::{
    ClientMsg, MailId, PaneId, RequestId, ServerMsg, WireHumanAnswer, WireMailDelivery,
    WireMailKind, WirePickOption, WireReply, WireRequest,
};

use crate::{
    connect_handshake, env_pane, fail, fail_code, json, resolve_single_pane, rpc, rpc_with_timeout,
};

pub(crate) const MAIL_USAGE: &str = "Usage:\n  \
  iskra mail send <target|human> <message> [--subject S] [--from PANE] [--app A] [--no-deliver] [--json]\n  \
  iskra mail ask <target> <question> [--subject S] [--from PANE] [--app A] [--no-deliver] [--timeout SEC] [--json]\n  \
  iskra mail reply <id> <message> [--to TARGET] [--from PANE] [--app A] [--no-deliver] [--json]\n  \
  iskra mail list [--pane TARGET] [--unread] [--all] [--json]\n  \
  iskra mail read <id> [--no-mark-read] [--json]\n  \
  iskra mail dismiss <id>";

fn request_rpc(socket: &Path, request: WireRequest) -> Result<WireReply, String> {
    let mut stream = connect_handshake(socket)?;
    let id = RequestId(1);
    write_frame_blocking(&mut stream, &ClientMsg::Request { id, request })
        .map_err(|e| e.to_string())?;
    match read_frame_blocking::<_, ServerMsg>(&mut stream).map_err(|e| e.to_string())? {
        Some(ServerMsg::Reply { reply, .. }) => Ok(reply),
        Some(ServerMsg::Error { message }) => Err(message),
        other => Err(format!("unexpected response: {other:?}")),
    }
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn format_age(now_ms: u64, since_ms: u64) -> String {
    let secs = now_ms.saturating_sub(since_ms) / 1000;
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
        _ => format!("{}d", secs / 86_400),
    }
}

fn parse_pane_arg(socket: &Path, raw: &str) -> PaneId {
    let stripped = raw.strip_prefix('%').unwrap_or(raw);
    if let Ok(id) = stripped.parse::<u64>() {
        return PaneId(id);
    }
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

/// `iskra inbox [--json]`
pub(crate) fn run_inbox(socket: &Path, args: &[String]) {
    let mut as_json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => as_json = true,
            "-h" | "--help" => {
                println!("Usage: iskra inbox [--json]");
                return;
            }
            other => fail(format!("unknown flag `{other}` for `iskra inbox`")),
        }
    }
    let snap = match request_rpc(socket, WireRequest::QueryInbox) {
        Ok(WireReply::Inbox(s)) => s,
        Ok(WireReply::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected response: {other:?}")),
        Err(e) => fail(e),
    };
    if as_json {
        println!("{}", json::inbox_snapshot(&snap));
        return;
    }
    if snap.attention.is_empty() && snap.questions.is_empty() && snap.mail.is_empty() {
        println!("Inbox is empty.");
        return;
    }
    let now = unix_now_ms();
    println!(
        "{:<10} {:<18} {:<12} {:<6} DETAIL",
        "KIND", "TARGET", "STATE", "AGE"
    );
    for it in &snap.attention {
        let kind = match (it.status.state, it.status.kind) {
            (
                iskra_proto::WireAgentState::Waiting,
                Some(iskra_proto::WireBlockedKind::Permission),
            ) => "permission",
            (iskra_proto::WireAgentState::Waiting, _) => "waiting",
            (iskra_proto::WireAgentState::Error, _) => "error",
            (iskra_proto::WireAgentState::Working, _) if it.status.is_stalled() => "stalled",
            (iskra_proto::WireAgentState::Done, _) => "done",
            _ => it.status.display_state(),
        };
        let target = format!("{}:{} %{}", it.session_name, it.tab_name, it.pane.0);
        let app = it.status.app.as_deref().unwrap_or("-");
        let detail = if !it.status.message.is_empty() {
            format!("{app}: {}", it.status.message)
        } else if let Some(ref t) = it.status.title {
            format!("{app}: {t}")
        } else {
            app.to_string()
        };
        println!(
            "{:<10} {:<18} {:<12} {:<6} {}",
            kind,
            target,
            it.status.display_state(),
            format_age(now, it.status.age_since_ms()),
            detail
        );
    }
    for q in &snap.questions {
        let target = q
            .pane
            .map(|p| format!("%{}", p.0))
            .unwrap_or_else(|| "-".to_string());
        let opts = if q.options.is_empty() {
            "free-text".to_string()
        } else {
            format!("{} options", q.options.len())
        };
        let detail = match q.title.as_deref() {
            Some(t) => format!("#{} {t}: {}", q.id.0, q.question),
            None => format!("#{} {}", q.id.0, q.question),
        };
        println!(
            "{:<10} {:<18} {:<12} {:<6} {}",
            "question",
            target,
            opts,
            format_age(now, q.created_at_ms),
            detail
        );
    }
    for m in &snap.mail {
        let target = m
            .to_pane
            .map(|p| format!("%{}", p.0))
            .unwrap_or_else(|| "human".to_string());
        let verified = if m.from_human { " [verified]" } else { "" };
        let preview = m
            .subject
            .as_deref()
            .unwrap_or_else(|| m.body.lines().next().unwrap_or(""));
        println!(
            "{:<10} {:<18} {:<12} {:<6} #{} from {}{}: {}",
            format!("mail:{}", m.kind.as_str()),
            target,
            m.delivery.as_str(),
            format_age(now, m.created_at_ms),
            m.id.0,
            m.from_label,
            verified,
            preview
        );
    }
}

/// `iskra ask-human <question> [--option TEXT]... [--title T] [--app A] [--pane ID] [--allow-custom] [--timeout SEC] [--json]`
pub(crate) fn run_ask_human(socket: &Path, args: &[String]) {
    let mut question: Option<String> = None;
    let mut title: Option<String> = None;
    let mut app: Option<String> = None;
    let mut pane: Option<PaneId> = env_pane();
    let mut options: Vec<WirePickOption> = Vec::new();
    let mut allow_custom = false;
    let mut timeout: Option<Duration> = None;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "Usage: iskra ask-human <question> [--option TEXT]... [--title T] [--app A] [--pane ID] [--allow-custom] [--timeout SEC] [--json]"
                );
                return;
            }
            "--title" => {
                i += 1;
                title = Some(
                    args.get(i)
                        .unwrap_or_else(|| fail("--title requires a value"))
                        .clone(),
                );
            }
            "--app" => {
                i += 1;
                app = Some(
                    args.get(i)
                        .unwrap_or_else(|| fail("--app requires a value"))
                        .clone(),
                );
            }
            "--pane" => {
                i += 1;
                let raw = args
                    .get(i)
                    .unwrap_or_else(|| fail("--pane requires a pane ID"));
                pane = Some(parse_pane_arg(socket, raw));
            }
            "--option" | "-o" => {
                i += 1;
                let raw = args
                    .get(i)
                    .unwrap_or_else(|| fail("--option requires a value"));
                let (value, label) = match raw.split_once('=') {
                    Some((v, l)) if !v.is_empty() && !l.is_empty() => {
                        (v.to_string(), l.to_string())
                    }
                    _ => (raw.clone(), raw.clone()),
                };
                options.push(WirePickOption {
                    value,
                    label,
                    detail: None,
                });
            }
            "--allow-custom" => allow_custom = true,
            "--timeout" => {
                i += 1;
                let secs: f64 = args
                    .get(i)
                    .unwrap_or_else(|| fail("--timeout requires seconds"))
                    .parse()
                    .unwrap_or_else(|_| fail("invalid --timeout value"));
                if !secs.is_finite() || secs <= 0.0 {
                    fail("--timeout must be > 0");
                }
                timeout = Some(Duration::from_secs_f64(secs));
            }
            "--json" => as_json = true,
            other if other.starts_with('-') => {
                fail(format!("unknown flag `{other}` for `iskra ask-human`"));
            }
            pos => {
                if question.is_none() {
                    question = Some(pos.to_string());
                } else {
                    fail(format!("unexpected argument `{pos}` for `iskra ask-human`"));
                }
            }
        }
        i += 1;
    }

    let question = question.unwrap_or_else(|| fail("`iskra ask-human` requires a question"));
    let msg = ClientMsg::AskHuman {
        pane,
        app,
        title,
        question,
        options,
        allow_custom,
    };

    match rpc_with_timeout(socket, msg, timeout) {
        Ok(ServerMsg::HumanQuestionAnswered { id, answer }) => match &answer {
            WireHumanAnswer::Answered { value, .. } => {
                if as_json {
                    println!("{}", json::human_answer(id, &answer));
                } else {
                    println!("{value}");
                }
            }
            WireHumanAnswer::Dismissed { reason } => {
                if as_json {
                    println!("{}", json::human_answer(id, &answer));
                } else {
                    eprintln!("dismissed: {reason}");
                }
                std::process::exit(1);
            }
        },
        Ok(ServerMsg::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected response: {other:?}")),
        Err((code, msg)) => fail_code(code, msg),
    }
}

/// `iskra mail <send|ask|reply|list|read|dismiss> ...`
pub(crate) fn run_mail(socket: &Path, args: &[String]) {
    match args.first().map(String::as_str) {
        Some("send") => run_mail_send(socket, &args[1..]),
        Some("ask") => run_mail_ask(socket, &args[1..]),
        Some("reply") => run_mail_reply(socket, &args[1..]),
        Some("list") | Some("ls") => run_mail_list(socket, &args[1..]),
        Some("read") => run_mail_read(socket, &args[1..]),
        Some("dismiss") => run_mail_dismiss(socket, &args[1..]),
        Some("-h") | Some("--help") | None => {
            println!("{MAIL_USAGE}");
        }
        Some(other) => fail(format!(
            "unknown `iskra mail` subcommand `{other}`\n{MAIL_USAGE}"
        )),
    }
}

fn run_mail_send(socket: &Path, args: &[String]) {
    let mut target: Option<String> = None;
    let mut body: Option<String> = None;
    let mut subject: Option<String> = None;
    let mut from_pane: Option<PaneId> = env_pane();
    let mut from_app: Option<String> = None;
    let mut deliver = true;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("{MAIL_USAGE}");
                return;
            }
            "--subject" | "-s" => {
                i += 1;
                subject = Some(
                    args.get(i)
                        .unwrap_or_else(|| fail("--subject requires a value"))
                        .clone(),
                );
            }
            "--from" => {
                i += 1;
                let raw = args
                    .get(i)
                    .unwrap_or_else(|| fail("--from requires a pane ID"));
                from_pane = Some(parse_pane_arg(socket, raw));
            }
            "--app" => {
                i += 1;
                from_app = Some(
                    args.get(i)
                        .unwrap_or_else(|| fail("--app requires a value"))
                        .clone(),
                );
            }
            "--no-deliver" => deliver = false,
            "--json" => as_json = true,
            other if other.starts_with('-') => {
                fail(format!("unknown flag `{other}` for `iskra mail send`"));
            }
            pos => {
                if target.is_none() {
                    target = Some(pos.to_string());
                } else if body.is_none() {
                    body = Some(pos.to_string());
                } else {
                    fail(format!("unexpected argument `{pos}` for `iskra mail send`"));
                }
            }
        }
        i += 1;
    }

    let target = target.unwrap_or_else(|| fail("usage: iskra mail send <target|human> <message>"));
    let body = body.unwrap_or_else(|| fail("usage: iskra mail send <target|human> <message>"));
    let to_pane = if matches!(target.as_str(), "human" | "inbox") {
        None
    } else {
        Some(resolve_target(socket, &target))
    };

    let sent = match request_rpc(
        socket,
        WireRequest::SendMail {
            from_pane,
            from_app,
            to_pane,
            kind: WireMailKind::Message,
            subject,
            body,
            reply_to: None,
            deliver_to_pty: deliver && to_pane.is_some(),
        },
    ) {
        Ok(WireReply::MailSent(m)) => m,
        Ok(WireReply::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected response: {other:?}")),
        Err(e) => fail(e),
    };

    if as_json {
        println!("{}", json::mail_message(&sent));
    } else {
        println!(
            "id={}\tdelivery={}",
            sent.id.0,
            delivery_text(&sent.delivery)
        );
    }
}

/// `failed` alone does not say what to do about it.
fn delivery_text(delivery: &WireMailDelivery) -> String {
    match delivery {
        WireMailDelivery::Failed { reason } => format!("{} ({reason})", delivery.as_str()),
        _ => delivery.as_str().to_string(),
    }
}

fn run_mail_ask(socket: &Path, args: &[String]) {
    let mut target: Option<String> = None;
    let mut body: Option<String> = None;
    let mut subject: Option<String> = None;
    let mut from_pane: Option<PaneId> = env_pane();
    let mut from_app: Option<String> = None;
    let mut deliver = true;
    let mut timeout: Option<Duration> = None;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("{MAIL_USAGE}");
                return;
            }
            "--subject" | "-s" => {
                i += 1;
                subject = Some(
                    args.get(i)
                        .unwrap_or_else(|| fail("--subject requires a value"))
                        .clone(),
                );
            }
            "--from" => {
                i += 1;
                let raw = args
                    .get(i)
                    .unwrap_or_else(|| fail("--from requires a pane ID"));
                from_pane = Some(parse_pane_arg(socket, raw));
            }
            "--app" => {
                i += 1;
                from_app = Some(
                    args.get(i)
                        .unwrap_or_else(|| fail("--app requires a value"))
                        .clone(),
                );
            }
            "--no-deliver" => deliver = false,
            "--timeout" => {
                i += 1;
                let secs: f64 = args
                    .get(i)
                    .unwrap_or_else(|| fail("--timeout requires seconds"))
                    .parse()
                    .unwrap_or_else(|_| fail("invalid --timeout value"));
                if !secs.is_finite() || secs <= 0.0 {
                    fail("--timeout must be > 0");
                }
                timeout = Some(Duration::from_secs_f64(secs));
            }
            "--json" => as_json = true,
            other if other.starts_with('-') => {
                fail(format!("unknown flag `{other}` for `iskra mail ask`"));
            }
            pos => {
                if target.is_none() {
                    target = Some(pos.to_string());
                } else if body.is_none() {
                    body = Some(pos.to_string());
                } else {
                    fail(format!("unexpected argument `{pos}` for `iskra mail ask`"));
                }
            }
        }
        i += 1;
    }

    let target = target.unwrap_or_else(|| fail("usage: iskra mail ask <target> <question>"));
    let body = body.unwrap_or_else(|| fail("usage: iskra mail ask <target> <question>"));
    let to_pane = Some(resolve_target(socket, &target));

    let sent = match request_rpc(
        socket,
        WireRequest::SendMail {
            from_pane,
            from_app,
            to_pane,
            kind: WireMailKind::Question,
            subject,
            body,
            reply_to: None,
            deliver_to_pty: deliver,
        },
    ) {
        Ok(WireReply::MailSent(m)) => m,
        Ok(WireReply::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected response: {other:?}")),
        Err(e) => fail(e),
    };

    if let WireMailDelivery::Failed { reason } = &sent.delivery {
        eprintln!(
            "question {} was not typed into the pane ({reason}); waiting for a reply from its mailbox",
            sent.id.0
        );
    }
    match rpc_with_timeout(socket, ClientMsg::WaitMailReply { id: sent.id }, timeout) {
        Ok(ServerMsg::MailReply {
            reply: Some(reply), ..
        }) => {
            if as_json {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "replied",
                        "question": json::mail_message_val(&sent),
                        "reply": json::mail_message_val(&reply),
                    })
                );
            } else {
                println!("{}", reply.body);
            }
        }
        Ok(ServerMsg::MailReply { gone: true, .. }) => {
            fail_code(7, "target pane exited before replying");
        }
        Ok(ServerMsg::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected response: {other:?}")),
        Err((code, msg)) => fail_code(code, msg),
    }
}

fn run_mail_reply(socket: &Path, args: &[String]) {
    let mut id_arg: Option<MailId> = None;
    let mut body: Option<String> = None;
    let mut to_target: Option<String> = None;
    let mut from_pane: Option<PaneId> = env_pane();
    let mut from_app: Option<String> = None;
    let mut deliver = true;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("{MAIL_USAGE}");
                return;
            }
            "--to" => {
                i += 1;
                to_target = Some(
                    args.get(i)
                        .unwrap_or_else(|| fail("--to requires a target"))
                        .clone(),
                );
            }
            "--from" => {
                i += 1;
                let raw = args
                    .get(i)
                    .unwrap_or_else(|| fail("--from requires a pane ID"));
                from_pane = Some(parse_pane_arg(socket, raw));
            }
            "--app" => {
                i += 1;
                from_app = Some(
                    args.get(i)
                        .unwrap_or_else(|| fail("--app requires a value"))
                        .clone(),
                );
            }
            "--no-deliver" => deliver = false,
            "--json" => as_json = true,
            other if other.starts_with('-') => {
                fail(format!("unknown flag `{other}` for `iskra mail reply`"));
            }
            pos => {
                if id_arg.is_none() {
                    let raw = pos.strip_prefix('#').unwrap_or(pos);
                    let id: u64 = raw
                        .parse()
                        .unwrap_or_else(|_| fail(format!("invalid mail id `{pos}`")));
                    id_arg = Some(MailId(id));
                } else if body.is_none() {
                    body = Some(pos.to_string());
                } else {
                    fail(format!(
                        "unexpected argument `{pos}` for `iskra mail reply`"
                    ));
                }
            }
        }
        i += 1;
    }

    let reply_to = id_arg.unwrap_or_else(|| fail("usage: iskra mail reply <id> <message>"));
    let body = body.unwrap_or_else(|| fail("usage: iskra mail reply <id> <message>"));
    let to_pane = to_target.as_deref().and_then(|t| {
        if matches!(t, "human" | "inbox") {
            None
        } else {
            Some(resolve_target(socket, t))
        }
    });

    let sent = match request_rpc(
        socket,
        WireRequest::SendMail {
            from_pane,
            from_app,
            to_pane,
            kind: WireMailKind::Reply,
            subject: None,
            body,
            reply_to: Some(reply_to),
            deliver_to_pty: deliver,
        },
    ) {
        Ok(WireReply::MailSent(m)) => m,
        Ok(WireReply::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected response: {other:?}")),
        Err(e) => fail(e),
    };

    if as_json {
        println!("{}", json::mail_message(&sent));
    } else {
        println!(
            "id={}\treply_to={}\tdelivery={}",
            sent.id.0,
            reply_to.0,
            delivery_text(&sent.delivery)
        );
    }
}

fn run_mail_list(socket: &Path, args: &[String]) {
    let mut pane: Option<PaneId> = None;
    let mut unread_only = false;
    let mut include_dismissed = false;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("{MAIL_USAGE}");
                return;
            }
            "--pane" => {
                i += 1;
                let raw = args
                    .get(i)
                    .unwrap_or_else(|| fail("--pane requires a target"));
                pane = Some(resolve_target(socket, raw));
            }
            "--unread" => unread_only = true,
            "--all" => include_dismissed = true,
            "--json" => as_json = true,
            other => fail(format!("unknown flag `{other}` for `iskra mail list`")),
        }
        i += 1;
    }

    let list = match request_rpc(
        socket,
        WireRequest::ListMail {
            pane,
            unread_only,
            include_dismissed,
        },
    ) {
        Ok(WireReply::MailList(l)) => l,
        Ok(WireReply::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected response: {other:?}")),
        Err(e) => fail(e),
    };

    if as_json {
        println!("{}", json::mail_list(&list));
        return;
    }
    if list.is_empty() {
        println!("No mail.");
        return;
    }
    println!(
        "{:<5} {:<8} {:<22} {:<8} {:<12} {:<8} SUBJECT/PREVIEW",
        "ID", "KIND", "FROM", "TO", "DELIVERY", "STATE"
    );
    for m in &list {
        let from = if m.from_human {
            format!("{} (verified)", m.from_label)
        } else {
            m.from_label.clone()
        };
        let to = m
            .to_pane
            .map(|p| format!("%{}", p.0))
            .unwrap_or_else(|| "human".to_string());
        let state = if m.dismissed {
            "dismissed"
        } else if m.read {
            "read"
        } else {
            "unread"
        };
        let preview = m
            .subject
            .as_deref()
            .unwrap_or_else(|| m.body.lines().next().unwrap_or(""));
        println!(
            "{:<5} {:<8} {:<22} {:<8} {:<12} {:<8} {}",
            m.id.0,
            m.kind.as_str(),
            from,
            to,
            m.delivery.as_str(),
            state,
            preview
        );
    }
}

fn run_mail_read(socket: &Path, args: &[String]) {
    let mut id_arg: Option<MailId> = None;
    let mut mark_read = true;
    let mut as_json = false;

    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{MAIL_USAGE}");
                return;
            }
            "--no-mark-read" => mark_read = false,
            "--json" => as_json = true,
            other if other.starts_with('-') => {
                fail(format!("unknown flag `{other}` for `iskra mail read`"));
            }
            pos => {
                if id_arg.is_none() {
                    let raw = pos.strip_prefix('#').unwrap_or(pos);
                    let id: u64 = raw
                        .parse()
                        .unwrap_or_else(|_| fail(format!("invalid mail id `{pos}`")));
                    id_arg = Some(MailId(id));
                } else {
                    fail(format!("unexpected argument `{pos}` for `iskra mail read`"));
                }
            }
        }
    }

    let id = id_arg.unwrap_or_else(|| fail("usage: iskra mail read <id>"));
    let msg = match request_rpc(socket, WireRequest::ReadMail { id, mark_read }) {
        Ok(WireReply::MailMessage(m)) => m,
        Ok(WireReply::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected response: {other:?}")),
        Err(e) => fail(e),
    };

    if as_json {
        println!("{}", json::mail_message(&msg));
        return;
    }
    let verified = if msg.from_human { " (verified)" } else { "" };
    let to = msg
        .to_pane
        .map(|p| format!("%{}", p.0))
        .unwrap_or_else(|| "human".to_string());
    println!("Id:       #{}", msg.id.0);
    println!("Kind:     {}", msg.kind.as_str());
    println!("From:     {}{}", msg.from_label, verified);
    println!("To:       {to}");
    if let Some(reply_to) = msg.reply_to {
        println!("Reply-To: #{}", reply_to.0);
    }
    println!("Delivery: {}", delivery_text(&msg.delivery));
    if let Some(ref subj) = msg.subject {
        println!("Subject:  {subj}");
    }
    println!();
    println!("{}", msg.body);
}

fn run_mail_dismiss(socket: &Path, args: &[String]) {
    let raw = args
        .first()
        .unwrap_or_else(|| fail("usage: iskra mail dismiss <id>"));
    if matches!(raw.as_str(), "-h" | "--help") {
        println!("{MAIL_USAGE}");
        return;
    }
    let id: u64 = raw
        .strip_prefix('#')
        .unwrap_or(raw)
        .parse()
        .unwrap_or_else(|_| fail(format!("invalid mail id `{raw}`")));
    match request_rpc(socket, WireRequest::DismissMail { id: MailId(id) }) {
        Ok(WireReply::Ok) => {}
        Ok(WireReply::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected response: {other:?}")),
        Err(e) => fail(e),
    }
}
