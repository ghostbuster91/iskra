//! `iskra history`: search, import and delete the shell commands the daemon has recorded
//! (ADR-0038).

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use iskra_proto::{
    WireHistoryEntry, WireHistoryImport, WireHistoryQuery, WireHistoryScope, WireReply, WireRequest,
};
use serde_json::{Value, json};

use crate::env_session;
use crate::inbox::request_rpc;

pub(crate) const HISTORY_USAGE: &str = "Usage:\n  \
  iskra history [WORD...] [--project | --dir | --session[=S]] [--cwd D] [--failed] [--every-run] [-n N] [--null | --json]\n  \
  iskra history import <file> [--json]\n  \
  iskra history delete <command> [--json]\n\n\
  Finds the shell commands iskra has recorded, best match first, or the newest without words. All\n  \
  words have to match; the letters of one can have others between them, unless it is written 'so.\n  \
  Words come after `--` if the first is `import` or `delete`.";

const DEFAULT_LIMIT: u32 = 50;

#[derive(Debug, PartialEq)]
enum Command {
    Help,
    Search(WireHistoryQuery, Output),
    Import { file: PathBuf, json: bool },
    Delete { text: String, json: bool },
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Output {
    /// A table on a terminal, else the commands, one after the other.
    Text,
    /// The commands, each followed by NUL.
    Null,
    Json,
}

/// What the arguments are read with.
struct Context {
    cwd: PathBuf,
    session: Option<String>,
}

pub(crate) fn run(socket: &Path, args: &[String]) -> Result<(), String> {
    let context = Context {
        cwd: working_dir()?,
        session: env_session(),
    };
    match parse(args, &context)? {
        Command::Help => {
            println!("{HISTORY_USAGE}");
            Ok(())
        }
        Command::Search(query, output) => {
            match request_rpc(socket, WireRequest::SearchHistory(query))? {
                WireReply::History(found) => print_found(&found, output),
                other => Err(refusal(other)),
            }
        }
        Command::Import { file, json } => {
            let path = std::path::absolute(&file)
                .ok()
                .and_then(|path| path.into_os_string().into_string().ok())
                .ok_or_else(|| format!("{} is not a UTF-8 path", file.display()))?;
            match request_rpc(socket, WireRequest::ImportHistory { path })? {
                WireReply::HistoryImported(done) => {
                    print_line(&if json {
                        imported_json(&done).to_string()
                    } else {
                        imported_text(&done)
                    });
                    Ok(())
                }
                other => Err(format!("{}: {}", file.display(), refusal(other))),
            }
        }
        Command::Delete { text, json } => {
            match request_rpc(socket, WireRequest::DeleteFromHistory { text })? {
                WireReply::HistoryDeleted { runs: 0, .. } => {
                    Err("no recorded command is exactly this".to_string())
                }
                WireReply::HistoryDeleted { runs, erased } => {
                    print_line(&if json {
                        json!({"runs": runs, "erased": erased}).to_string()
                    } else {
                        deleted_text(runs, erased)
                    });
                    Ok(())
                }
                other => Err(refusal(other)),
            }
        }
    }
}

/// The directory as the shell shows it: the history has it like that, symbolic links included.
fn working_dir() -> Result<PathBuf, String> {
    let real = std::env::current_dir().map_err(|e| format!("cannot determine cwd: {e}"))?;
    let shown = std::env::var_os("PWD").map(PathBuf::from);
    Ok(shown
        .filter(|pwd| pwd.is_absolute() && pwd.canonicalize().is_ok_and(|p| p == real))
        .unwrap_or(real))
}

fn refusal(reply: WireReply) -> String {
    match reply {
        WireReply::Error { message } => message,
        other => format!("unexpected response: {}", other.name()),
    }
}

fn parse(args: &[String], context: &Context) -> Result<Command, String> {
    let wrong = |what: String| format!("{what}\n{HISTORY_USAGE}");
    let one = |args: &[String]| {
        let json = args.iter().any(|a| a == "--json");
        let mut rest = args.iter().filter(|a| *a != "--json" && *a != "--");
        match (rest.next(), rest.next()) {
            (Some(one), None) => Ok((one.clone(), json)),
            _ => Err(wrong("expected one argument, in quotes".to_string())),
        }
    };
    match args.first().map(String::as_str) {
        Some("import") => {
            let (file, json) = one(&args[1..])?;
            let file = context.cwd.join(file);
            return Ok(Command::Import { file, json });
        }
        Some("delete") => {
            let (text, json) = one(&args[1..])?;
            return Ok(Command::Delete { text, json });
        }
        _ => {}
    }

    #[derive(Clone, Copy, PartialEq)]
    enum In {
        Project,
        Dir,
        Session,
    }
    let mut words: Vec<&str> = Vec::new();
    let mut scope: Option<In> = None;
    let mut session = None;
    let mut cwd = context.cwd.clone();
    let mut output = Output::Text;
    let (mut failed, mut every_run, mut limit) = (false, false, DEFAULT_LIMIT);
    let mut args = args.iter().map(String::as_str).peekable();
    while let Some(arg) = args.next() {
        let chosen = match arg {
            "-h" | "--help" => return Ok(Command::Help),
            "--" => {
                words.extend(args);
                break;
            }
            "--project" => Some(In::Project),
            "--dir" => Some(In::Dir),
            "--session" => Some(In::Session),
            _ => None,
        };
        if let Some(chosen) = chosen {
            if scope.is_some_and(|scope| scope != chosen) {
                return Err(wrong(
                    "only one of --project, --dir and --session".to_string(),
                ));
            }
            scope = Some(chosen);
            continue;
        }
        let mut value = || {
            args.next()
                .ok_or_else(|| wrong(format!("missing value for {arg}")))
        };
        match arg {
            "--cwd" => cwd = context.cwd.join(value()?),
            "-n" => {
                let n = value()?;
                limit = n
                    .parse()
                    .map_err(|_| wrong(format!("-n takes a number, not `{n}`")))?;
            }
            "--failed" => failed = true,
            "--every-run" => every_run = true,
            "--null" => output = Output::Null,
            "--json" => output = Output::Json,
            _ if arg.starts_with("--session=") => {
                scope = Some(In::Session);
                session = arg.strip_prefix("--session=").map(str::to_string);
            }
            _ if arg.starts_with('-') && arg.len() > 1 => {
                return Err(wrong(format!("unknown flag `{arg}`")));
            }
            word => words.push(word),
        }
    }
    let dir = || {
        cwd.to_str()
            .map(str::to_string)
            .ok_or_else(|| format!("{} is not a UTF-8 path", cwd.display()))
    };
    let scope = match scope {
        None => WireHistoryScope::Everything,
        Some(In::Project) => WireHistoryScope::ProjectOf(dir()?),
        Some(In::Dir) => WireHistoryScope::Dir(dir()?),
        Some(In::Session) => WireHistoryScope::Session(
            session
                .or_else(|| context.session.clone())
                .ok_or("not in an iskra session: name one with --session=NAME")?,
        ),
    };
    let query = WireHistoryQuery {
        words: words.join(" "),
        scope,
        failed,
        every_run,
        limit,
    };
    Ok(Command::Search(query, output))
}

/// Ignores write errors, so that `iskra history | head` ends quietly.
fn print_line(line: &str) {
    let _ = writeln!(io::stdout().lock(), "{line}");
}

fn print_found(found: &[WireHistoryEntry], output: Output) -> Result<(), String> {
    let mut stdout = io::stdout().lock();
    let text = match output {
        Output::Json => {
            let entries: Vec<Value> = found.iter().map(entry_json).collect();
            format!("{}\n", Value::Array(entries))
        }
        Output::Null => found.iter().map(|e| format!("{}\0", e.text)).collect(),
        Output::Text if stdout.is_terminal() => {
            let now = UNIX_EPOCH.elapsed().unwrap_or_default().as_millis() as i64;
            found.iter().map(|e| row(e, now)).collect()
        }
        Output::Text => found.iter().map(|e| format!("{}\n", e.text)).collect(),
    };
    let _ = stdout.write_all(text.as_bytes());
    if found.is_empty() {
        // Like `grep`.
        std::process::exit(1);
    }
    Ok(())
}

fn entry_json(e: &WireHistoryEntry) -> Value {
    json!({
        "command": e.text,
        "host": e.host,
        "cwd": e.dir,
        "project": e.project,
        "session": e.session,
        "started_ms": e.started_ms,
        "duration_ms": e.duration_ms,
        "exit": e.exit,
        "runs": e.runs,
    })
}

/// How long ago, how long it took, the exit code of one that failed, and the command.
fn row(e: &WireHistoryEntry, now_ms: i64) -> String {
    let age = e
        .started_ms
        .map(|started| in_one_unit((now_ms - started).max(0)))
        .unwrap_or_default();
    let took = e.duration_ms.map(in_one_unit).unwrap_or_default();
    let exit = match e.exit {
        None | Some(0) => format!("{:>3}", ""),
        // Padded before it is colored: the escape sequences have a width for `format!`.
        Some(code) => format!("\x1b[31m{:>3}\x1b[0m", code),
    };
    format!("{age:>4}  {took:>5}  {exit}  {}\n", printable(&e.text))
}

/// `850ms`, `12s`, `5m`, `3h`, `40d`.
fn in_one_unit(ms: i64) -> String {
    let seconds = ms / 1000;
    match seconds {
        0 => format!("{ms}ms"),
        1..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86_400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86_400),
    }
}

/// `text` on one line, with nothing in it a terminal would act on.
fn printable(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            let escaped = c.is_control().then(|| c.escape_default());
            let plain = (!c.is_control()).then_some(c);
            escaped.into_iter().flatten().chain(plain)
        })
        .collect()
}

fn imported_text(done: &WireHistoryImport) -> String {
    let mut text = format!("{} added, {} already there", done.added, done.known);
    for (n, what) in [
        (
            done.completed,
            "already there, now with directory and outcome",
        ),
        (done.ignored, "left out as [history] says"),
        (done.unusable, "of another host or not UTF-8"),
    ] {
        if n > 0 {
            text += &format!(", {n} {what}");
        }
    }
    text
}

fn imported_json(done: &WireHistoryImport) -> Value {
    json!({
        "added": done.added,
        "completed": done.completed,
        "known": done.known,
        "ignored": done.ignored,
        "unusable": done.unusable,
    })
}

fn deleted_text(runs: u32, erased: bool) -> String {
    let mut text = match runs {
        1 => "1 run deleted.".to_string(),
        n => format!("{n} runs deleted."),
    };
    if !erased {
        text += " Another iskra-server keeps the text on the disk for a moment longer.";
    }
    text + " zsh has a history of its own, which may still have it."
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_line(line: &str) -> Result<Command, String> {
        let args: Vec<String> = line.split(' ').map(str::to_string).collect();
        let context = Context {
            cwd: PathBuf::from("/src/app"),
            session: Some("work".to_string()),
        };
        parse(&args, &context)
    }

    fn search(line: &str) -> (WireHistoryQuery, Output) {
        match parse_line(line) {
            Ok(Command::Search(query, output)) => (query, output),
            other => panic!("{line}: {other:?}"),
        }
    }

    #[test]
    fn words_and_flags_come_in_any_order() {
        let all = WireHistoryQuery {
            words: "gco main".to_string(),
            scope: WireHistoryScope::Everything,
            failed: false,
            every_run: false,
            limit: DEFAULT_LIMIT,
        };
        assert_eq!(search("gco main"), (all.clone(), Output::Text));
        let narrow = WireHistoryQuery {
            scope: WireHistoryScope::ProjectOf("/src/app/lib".to_string()),
            failed: true,
            every_run: true,
            limit: 7,
            ..all.clone()
        };
        let line = "gco --project --failed -n 7 main --every-run --cwd lib --json";
        assert_eq!(search(line), (narrow, Output::Json));
        for (line, scope) in [
            ("--dir x", WireHistoryScope::Dir("/src/app".to_string())),
            ("--session x", WireHistoryScope::Session("work".to_string())),
            ("--session=b x", WireHistoryScope::Session("b".to_string())),
        ] {
            let (query, _) = search(line);
            assert_eq!((query.scope, query.words.as_str()), (scope, "x"), "{line}");
        }
        assert_eq!(search("-- import --json").0.words, "import --json");
        for wrong in [
            "--project --dir",
            "-n x",
            "-n",
            "--nope",
            "import",
            "import a b",
        ] {
            assert!(parse_line(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_row_is_one_line_a_terminal_only_shows() {
        let mut entry = WireHistoryEntry {
            host: "here".to_string(),
            text: "echo 'a\x1b]0;x\x07'\nls ż".to_string(),
            dir: None,
            project: None,
            session: None,
            started_ms: Some(1_000),
            duration_ms: Some(61_000),
            exit: Some(2),
            runs: 1,
            score: 0,
        };
        assert_eq!(
            row(&entry, 3 * 3600 * 1000 + 1_000),
            "  3h     1m  \x1b[31m  2\x1b[0m  echo 'a\\u{1b}]0;x\\u{7}'\\nls ż\n"
        );
        entry.text = "true".to_string();
        (entry.started_ms, entry.duration_ms, entry.exit) = (None, Some(12), Some(0));
        assert_eq!(row(&entry, 0), "       12ms       true\n");
    }
}
