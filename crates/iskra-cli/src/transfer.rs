//! `iskra upload` / `iskra download` and `iskra transfer`, their other end on the remote host
//! ([ADR-0032](../../../docs/adr/0032-file-transfer-over-the-ssh-master.md)).
//!
//! Both run `iskra transfer …` on the host through the ssh master `iskra remote` and the window
//! use, opening one when there is none, and pass the files through its pipes as an
//! `iskra-transfer` stream. Neither daemon takes part. The window uploads what is dropped on a
//! remote pane by running `iskra upload --stage`.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};

use iskra_proto::remote::RemoteTarget;
use iskra_transfer::{AskedFor, Clash, PackError, pack, sources, stage, unpack};
use serde_json::json;

use crate::fail;
use crate::remote::{MasterMode, ensure_master, target_for};

const UPLOAD_USAGE: &str = "usage: iskra upload <host> <path>... [--to DIR | --stage] [--force] \
[--max-bytes N] [--remote-bin PATH] [--batch] [--json]";
const DOWNLOAD_USAGE: &str = "usage: iskra download <host> <path>... [--to DIR] [--force] \
[--remote-bin PATH] [--batch] [--json]";
const TRANSFER_USAGE: &str = "usage: iskra transfer receive [--to DIR | --stage] [--force] | iskra transfer send -- <path>...";

#[derive(Debug, Default, PartialEq, Eq)]
struct Opts {
    host: String,
    paths: Vec<String>,
    to: Option<String>,
    stage: bool,
    force: bool,
    max_bytes: Option<u64>,
    remote_bin: Option<String>,
    batch: bool,
    json: bool,
}

/// Which of the two commands is parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Upload,
    Download,
}

fn parse(direction: Direction, args: &[String]) -> Result<Opts, String> {
    let usage = match direction {
        Direction::Upload => UPLOAD_USAGE,
        Direction::Download => DOWNLOAD_USAGE,
    };
    let upload = direction == Direction::Upload;
    let mut opts = Opts::default();
    let mut words: Vec<String> = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{arg} needs a value\n{usage}"))
        };
        match arg.as_str() {
            "--to" => opts.to = Some(value()?),
            "--remote-bin" => opts.remote_bin = Some(value()?),
            "--max-bytes" if upload => {
                let n = value()?;
                opts.max_bytes = Some(n.parse().map_err(|_| format!("bad --max-bytes {n}"))?);
            }
            "--stage" if upload => opts.stage = true,
            "--force" => opts.force = true,
            "--batch" => opts.batch = true,
            "--json" => opts.json = true,
            "--" => {
                words.extend(it.by_ref().cloned());
            }
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option {flag}\n{usage}"));
            }
            _ => words.push(arg.clone()),
        }
    }
    let mut words = words.into_iter();
    // A host that starts with `-` would be an option to ssh.
    opts.host = words
        .next()
        .filter(|h| !h.is_empty() && !h.starts_with('-'))
        .ok_or(usage)?;
    opts.paths = words.collect();
    if opts.paths.is_empty() || opts.paths.iter().any(String::is_empty) {
        return Err(usage.to_string());
    }
    if opts.stage && (opts.to.is_some() || opts.force) {
        return Err("--stage picks a new directory; it takes no --to or --force".to_string());
    }
    Ok(opts)
}

/// The host, through the master this process was started for when that leads there, else the one
/// `iskra remote` and the window would use. Opens a master when none is running.
fn reach(opts: &Opts) -> Result<RemoteTarget, String> {
    let remote_bin = opts.remote_bin.clone();
    let target = match RemoteTarget::from_env().filter(|t| t.host == opts.host) {
        Some(target) => RemoteTarget {
            remote_bin: remote_bin.unwrap_or_else(|| target.remote_bin.clone()),
            ..target
        },
        None => target_for(&opts.host, remote_bin)?.0,
    };
    let mode = if opts.batch {
        MasterMode::Batch
    } else {
        MasterMode::Terminal
    };
    ensure_master(&target, mode).map_err(|e| e.message().to_string())?;
    Ok(target)
}

/// Start `iskra <args>` on the remote with pipes to it.
fn spawn(target: &RemoteTarget, args: &[&str]) -> Result<Child, String> {
    let child = Command::new(&target.ssh)
        .args(target.iskra_args(args))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", target.ssh))?;
    // Outlive ssh when told to end (Ctrl+C, a closed pane, `kill`), so a half-done download is
    // removed: its stream ends with ssh.
    SSH.store(child.id().cast_signed(), Ordering::Relaxed);
    let end_ssh = end_ssh as extern "C" fn(libc::c_int);
    for signal in [libc::SIGINT, libc::SIGHUP, libc::SIGTERM] {
        // SAFETY: the handler only reads an atomic and calls `kill`, which signals may do.
        unsafe {
            libc::signal(signal, end_ssh as libc::sighandler_t);
        }
    }
    Ok(child)
}

/// The ssh of the transfer; 0 when it has ended.
static SSH: AtomicI32 = AtomicI32::new(0);

extern "C" fn end_ssh(_signal: libc::c_int) {
    let ssh = SSH.load(Ordering::Relaxed);
    if ssh > 0 {
        // SAFETY: a plain syscall, on our own child.
        unsafe {
            libc::kill(ssh, libc::SIGTERM);
        }
    }
}

/// The last meaningful error line on the remote's stderr (ignoring `skipped ...` notices).
fn stderr_error_line(stderr: &[u8]) -> Option<String> {
    let stderr = String::from_utf8_lossy(stderr);
    stderr
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty() && !l.starts_with("skipped "))
        .map(|l| l.strip_prefix("error: ").unwrap_or(l).to_string())
}

/// What the remote `iskra` said went wrong.
fn remote_error(host: &str, stderr: &[u8], status: std::process::ExitStatus) -> String {
    match stderr_error_line(stderr) {
        Some(l) if l.contains("unknown command `transfer`") => {
            format!("{host}: its iskra is too old to transfer files; install this version there")
        }
        Some(l) => format!("{host}: {l}"),
        None => format!("{host}: iskra failed there ({status})"),
    }
}

fn upload(opts: &Opts, target: &RemoteTarget) -> Result<Vec<String>, String> {
    let paths: Vec<PathBuf> = opts.paths.iter().map(PathBuf::from).collect();
    let clash = if opts.stage {
        Clash::Rename
    } else {
        Clash::Refuse
    };
    let sources = sources(&paths, clash)?;
    let mut args = vec!["transfer", "receive"];
    if opts.stage {
        args.push("--stage");
    }
    if opts.force {
        args.push("--force");
    }
    if let Some(to) = &opts.to {
        args.extend(["--to", to]);
    }
    let mut child = spawn(target, &args)?;
    let stdin = child.stdin.take().ok_or("ssh has no stdin")?;
    // On a thread: the remote may answer, or fail, while files are still being sent.
    let (packed, out) = std::thread::scope(|scope| {
        let packing = scope.spawn(|| {
            // Moved in, so the pipe closes at the end.
            let stdin = stdin;
            pack(&sources, opts.max_bytes, &stdin, &mut warn_skipped)
        });
        let out = child.wait_with_output();
        SSH.store(0, Ordering::Relaxed);
        (packing.join(), out)
    });
    let out = out.map_err(|e| format!("ssh: {e}"))?;
    let packed = packed.map_err(|_| "sending the files failed".to_string())?;
    // A file that could not be read is the cause; the remote only repeats it.
    if let Err(PackError::Source(msg)) = packed {
        return Err(msg);
    }
    if !out.status.success() {
        return Err(remote_error(&opts.host, &out.stderr, out.status));
    }
    packed.map_err(|e| format!("{}: {e}", opts.host))?;
    received_paths(&out.stdout)
        .ok_or_else(|| format!("{}: did not say where the files are", opts.host))
}

/// The paths in the line `iskra transfer receive` printed; a login script may have printed more.
fn received_paths(stdout: &[u8]) -> Option<Vec<String>> {
    String::from_utf8_lossy(stdout)
        .lines()
        .rev()
        .find_map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).ok()?;
            value
                .get("iskra_received")?
                .as_array()?
                .iter()
                .map(|p| p.as_str().map(str::to_string))
                .collect()
        })
}

fn download(opts: &Opts, target: &RemoteTarget) -> Result<Vec<String>, String> {
    let dest = destination(opts.to.as_deref())?;
    let mut args = vec!["transfer", "send", "--"];
    args.extend(opts.paths.iter().map(String::as_str));
    let mut child = spawn(target, &args)?;
    drop(child.stdin.take());
    let stdout = child.stdout.take().ok_or("ssh has no stdout")?;
    let mut stderr = child.stderr.take().ok_or("ssh has no stderr")?;
    let (unpacked, cut_off, said) = std::thread::scope(|scope| {
        let said = scope.spawn(move || {
            let mut said = Vec::new();
            let _ = stderr.read_to_end(&mut said);
            said
        });
        // Takes the pipe, so a remote still sending after an error here is stopped.
        let asked_for = AskedFor::new(&opts.paths);
        let unpacked = unpack(stdout, &dest, opts.force, Some(&asked_for));
        // When `unpack` hit EOF the remote already closed stdout; let ssh exit with its real
        // status and stderr instead of killing it.
        let cut_off = matches!(&unpacked, Err(e) if e == "the transfer was cut off");
        if unpacked.is_err() && !cut_off {
            let _ = child.kill();
        }
        (unpacked, cut_off, said.join().unwrap_or_default())
    });
    let status = child.wait();
    SSH.store(0, Ordering::Relaxed);
    let status = status.map_err(|e| format!("ssh: {e}"))?;
    let has_remote_err = said
        .split(|&b| b == b'\n')
        .any(|line| line.starts_with(b"error: "));
    match unpacked {
        Ok(names) => {
            // What the remote left out.
            let _ = std::io::stderr().write_all(&said);
            joined(&dest, &names)
        }
        // The remote's own words say more than that its stream ended.
        Err(_)
            if has_remote_err
                || status.code() == Some(127)
                || (cut_off && stderr_error_line(&said).is_some()) =>
        {
            Err(remote_error(&opts.host, &said, status))
        }
        Err(e) => Err(e),
    }
}

fn warn_skipped(path: &Path) {
    eprintln!("skipped {}: not a file or a directory", path.display());
}

/// The directory `--to` names, absolute; the current one by default. On the remote that is the
/// home directory, and `~/` works although no shell expanded it.
fn destination(to: Option<&str>) -> Result<PathBuf, String> {
    let dir = expand_home(to.unwrap_or("."));
    dir.canonicalize()
        .map_err(|e| format!("{}: {e}", dir.display()))
}

fn expand_home(path: &str) -> PathBuf {
    let rest = match path {
        "~" => Some(""),
        _ => path.strip_prefix("~/").map(|r| r.trim_start_matches('/')),
    };
    match (rest, std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

fn joined(dir: &Path, names: &[String]) -> Result<Vec<String>, String> {
    names
        .iter()
        .map(|name| {
            dir.join(name)
                .into_os_string()
                .into_string()
                .map_err(|_| format!("{}: the path is not UTF-8", dir.display()))
        })
        .collect()
}

fn report(opts: &Opts, result: Result<Vec<String>, String>) -> ! {
    let paths = result.unwrap_or_else(|e| fail(e));
    if opts.json {
        println!("{}", json!({ "paths": paths }));
    } else {
        for path in paths {
            println!("{path}");
        }
    }
    std::process::exit(0);
}

/// `iskra upload <host> <path>...`: prints where the files are on the host.
pub(crate) fn upload_main(args: &[String]) -> ! {
    let opts = parse(Direction::Upload, args).unwrap_or_else(|e| fail(e));
    let result = reach(&opts).and_then(|target| upload(&opts, &target));
    report(&opts, result)
}

/// `iskra download <host> <path>...`: prints where the files are here.
pub(crate) fn download_main(args: &[String]) -> ! {
    let opts = parse(Direction::Download, args).unwrap_or_else(|e| fail(e));
    let result = reach(&opts).and_then(|target| download(&opts, &target));
    report(&opts, result)
}

/// `iskra transfer receive|send`: the end of an upload or a download on the remote host.
pub(crate) fn transfer_main(args: &[String]) -> ! {
    let done = match args.split_first() {
        Some((verb, rest)) if verb == "receive" => receive(rest),
        Some((verb, rest)) if verb == "send" => send(rest),
        _ => Err(TRANSFER_USAGE.to_string()),
    };
    match done {
        Ok(()) => std::process::exit(0),
        Err(e) => fail(e),
    }
}

fn receive(args: &[String]) -> Result<(), String> {
    let (mut to, mut staged, mut force) = (None, false, false);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--to" => to = Some(it.next().ok_or(TRANSFER_USAGE)?.as_str()),
            "--stage" => staged = true,
            "--force" => force = true,
            _ => return Err(TRANSFER_USAGE.to_string()),
        }
    }
    let dir = if staged {
        stage::create().map_err(|e| format!("cannot keep the files: {e}"))?
    } else {
        destination(to)?
    };
    let paths =
        unpack(std::io::stdin().lock(), &dir, force, None).and_then(|names| joined(&dir, &names));
    match paths {
        Ok(paths) => {
            println!("{}", json!({ "iskra_received": paths }));
            Ok(())
        }
        Err(e) => {
            if staged {
                let _ = std::fs::remove_dir_all(&dir);
            }
            Err(e)
        }
    }
}

fn send(args: &[String]) -> Result<(), String> {
    let paths: Vec<PathBuf> = match args.split_first() {
        Some((dashes, paths)) if dashes == "--" && !paths.is_empty() => {
            paths.iter().map(|p| expand_home(p)).collect()
        }
        _ => return Err(TRANSFER_USAGE.to_string()),
    };
    let sources = sources(&paths, Clash::Refuse)?;
    pack(&sources, None, std::io::stdout().lock(), &mut warn_skipped).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::tests::write_script;

    fn parsed(direction: Direction, args: &[&str]) -> Result<Opts, String> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        parse(direction, &args)
    }

    #[test]
    fn parses_upload_and_download_arguments() {
        let o = parsed(
            Direction::Upload,
            &["box", "a", "--to", "in", "--json", "--", "-b", "--to"],
        )
        .unwrap();
        assert_eq!(o.host, "box");
        assert_eq!(o.paths, ["a", "-b", "--to"]);
        assert_eq!(o.to.as_deref(), Some("in"));
        assert!(o.json && !o.force && !o.stage);

        let o = parsed(
            Direction::Upload,
            &["--stage", "--batch", "--max-bytes", "10", "--", "box", "a"],
        )
        .unwrap();
        assert!(o.stage && o.batch);
        assert_eq!((o.host.as_str(), o.max_bytes), ("box", Some(10)));

        for bad in [
            &[][..],
            &["box"],
            &["box", ""],
            &["box", "a", "--bogus"],
            &["box", "a", "--to"],
            &["box", "a", "--stage", "--to", "x"],
            &["box", "a", "--stage", "--force"],
            &["box", "a", "--max-bytes", "many"],
            &["--", "-oProxyCommand=x", "a"],
        ] {
            assert!(parsed(Direction::Upload, bad).is_err(), "{bad:?}");
        }
        assert!(parsed(Direction::Download, &["box", "a", "--force"]).is_ok());
        assert!(parsed(Direction::Download, &["box", "a", "--stage"]).is_err());
    }

    #[test]
    fn finds_the_paths_after_a_banner() {
        assert_eq!(
            received_paths(b"Welcome\n\xff\xfe non-utf8\n42\n{\"iskra_received\":[\"/h/a b\"]}\n"),
            Some(vec!["/h/a b".to_string()])
        );
        assert_eq!(
            received_paths(b"{\"iskra_received\":[\"/old\"]}\n{\"iskra_received\":[\"/new\"]}\n"),
            Some(vec!["/new".to_string()])
        );
        assert_eq!(received_paths(b"Welcome\n"), None);
    }

    #[test]
    fn expand_home_keeps_double_slash_inside_home() {
        let Some(home) = std::env::var_os("HOME") else {
            return;
        };
        let home = PathBuf::from(home);
        assert_eq!(expand_home("~"), home);
        assert_eq!(expand_home("~/work/in"), home.join("work/in"));
        assert_eq!(expand_home("~//etc/passwd"), home.join("etc/passwd"));
        assert_eq!(expand_home("rel/path"), PathBuf::from("rel/path"));
        assert_eq!(expand_home("/abs/path"), PathBuf::from("/abs/path"));
    }

    #[test]
    fn download_unpacks_streams_and_surfaces_remote_and_ssh_errors() {
        let dir = std::env::temp_dir().join(format!(
            "iskra-transfer-cli-{}-{}",
            std::process::id(),
            stage::KEEP.as_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let src = dir.join("src");
        let dest = dir.join("dest");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(src.join("report.txt"), "v1\n").unwrap();

        let mut stream = b"Welcome to box\n".to_vec();
        let srcs = sources(&[src.join("report.txt")], Clash::Refuse).unwrap();
        pack(&srcs, None, &mut stream, &mut |_| {}).unwrap();
        let stream_file = dir.join("stream.bin");
        std::fs::write(&stream_file, &stream).unwrap();

        let ssh = dir.join("ssh");
        let target = RemoteTarget {
            host: "box".to_string(),
            control: dir.join("box.ctl"),
            ssh: ssh.display().to_string(),
            remote_bin: "iskra".to_string(),
        };
        let make_opts = |force: bool| Opts {
            host: "box".to_string(),
            paths: vec!["report.txt".to_string()],
            to: Some(dest.display().to_string()),
            force,
            ..Opts::default()
        };

        // 1. Successful download with a skipped notice on stderr.
        write_script(
            &ssh,
            &format!(
                "#!/bin/sh\necho 'skipped /sock: not a file or a directory' >&2\ncat '{}'\n",
                stream_file.display()
            ),
        );
        let paths = download(&make_opts(false), &target).unwrap();
        assert_eq!(paths, [dest.join("report.txt").display().to_string()]);
        assert_eq!(
            std::fs::read_to_string(dest.join("report.txt")).unwrap(),
            "v1\n"
        );

        // 2. Existing file is refused without --force even when stderr has `skipped ...`.
        let err = download(&make_opts(false), &target).unwrap_err();
        assert!(err.ends_with("report.txt already exists"), "{err}");

        // 3. --force replaces the file.
        std::fs::write(dest.join("report.txt"), "old\n").unwrap();
        download(&make_opts(true), &target).unwrap();
        assert_eq!(
            std::fs::read_to_string(dest.join("report.txt")).unwrap(),
            "v1\n"
        );

        // The remote sends a file nobody asked it for.
        let other = Opts {
            paths: vec!["notes.txt".to_string()],
            ..make_opts(true)
        };
        std::fs::write(dest.join("report.txt"), "mine\n").unwrap();
        let err = download(&other, &target).unwrap_err();
        assert_eq!(err, "refused report.txt: it was not asked for");
        assert_eq!(
            std::fs::read_to_string(dest.join("report.txt")).unwrap(),
            "mine\n"
        );

        // 4. Old remote iskra preceded by an ssh warning reports "too old".
        write_script(
            &ssh,
            "#!/bin/sh\necho 'Warning: Permanently added box' >&2\necho 'error: unknown command `transfer`' >&2\nexit 1\n",
        );
        let err = download(&make_opts(true), &target).unwrap_err();
        assert!(err.contains("too old to transfer files"), "{err}");

        // 5. SSH transport error (exit 255) without `error: ` prefix is surfaced.
        write_script(
            &ssh,
            "#!/bin/sh\necho 'Connection closed by remote host' >&2\nexit 255\n",
        );
        let err = download(&make_opts(true), &target).unwrap_err();
        assert_eq!(err, "box: Connection closed by remote host");

        // 6. Cut off after only a `skipped ...` notice reports cut-off, not the notice.
        write_script(
            &ssh,
            "#!/bin/sh\necho 'skipped /sock: not a file or a directory' >&2\nexit 1\n",
        );
        let err = download(&make_opts(true), &target).unwrap_err();
        assert_eq!(err, "the transfer was cut off");

        // 7. Upload streams packed files and reads `iskra_received` after non-UTF-8 banner bytes.
        let captured = dir.join("captured.bin");
        write_script(
            &ssh,
            &format!(
                "#!/bin/sh\ncat > '{}'\nprintf 'banner \\377\\n{{\"iskra_received\":[\"/remote/report.txt\"]}}\\n'\n",
                captured.display()
            ),
        );
        let up_opts = Opts {
            host: "box".to_string(),
            paths: vec![src.join("report.txt").display().to_string()],
            ..Opts::default()
        };
        let uploaded = upload(&up_opts, &target).unwrap();
        assert_eq!(uploaded, ["/remote/report.txt"]);
        let verify = dir.join("verify");
        std::fs::create_dir_all(&verify).unwrap();
        let bytes = std::fs::read(&captured).unwrap();
        assert_eq!(
            unpack(&bytes[..], &verify, false, None).unwrap(),
            ["report.txt"]
        );
        assert_eq!(
            std::fs::read_to_string(verify.join("report.txt")).unwrap(),
            "v1\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
