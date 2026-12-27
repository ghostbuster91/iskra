//! Loads iskra's shell integration into the shells the daemon starts (ADR-0034).
//!
//! zsh reads its startup files from `$ZDOTDIR`, so the daemon points that at a directory of its
//! own. The `.zshenv` there gives `ZDOTDIR` back its value, reads the user's files and loads the
//! plugin at the first prompt. The scripts are part of the binary, so they always match it.

use iskra_proto::log_line;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const ZSH_BOOTSTRAP: &str = include_str!("../../../contrib/shell/bootstrap.zshenv");
const ZSH_PLUGIN: &str = include_str!("../../../contrib/shell/iskra.plugin.zsh");

const ZSH_FILES: [(&str, &str); 2] = [("iskra.plugin.zsh", ZSH_PLUGIN), (".zshenv", ZSH_BOOTSTRAP)];

/// The directory shells are pointed at: `server-v59.shell` for `server-v59.sock`. Written when
/// the first shell that needs it starts. It outlives the daemon, as its lock file does: the next
/// one writes it again.
pub(crate) struct ShellFiles {
    dir: PathBuf,
    written: bool,
}

impl ShellFiles {
    pub(crate) fn beside(socket: &Path) -> Self {
        Self {
            dir: socket.with_extension("shell"),
            written: false,
        }
    }

    /// The variables that make `shell` load the integration, for a pane that starts with `env` on
    /// top of the daemon's own environment. Empty for a shell iskra has no integration for, and
    /// when the files can't be written: the shell then starts as it would without iskra.
    pub(crate) fn env_for(
        &mut self,
        shell: &str,
        env: &[(&str, String)],
    ) -> Vec<(&'static str, String)> {
        if Path::new(shell).file_name().is_none_or(|n| n != "zsh") {
            return Vec::new();
        }
        let own_zdotdir = match env.iter().rev().find(|(name, _)| *name == "ZDOTDIR") {
            Some((_, value)) => Some(value.clone()),
            None => match std::env::var("ZDOTDIR") {
                Ok(value) => Some(value),
                Err(std::env::VarError::NotPresent) => None,
                // Could not be handed back unchanged.
                Err(std::env::VarError::NotUnicode(_)) => return Vec::new(),
            },
        };
        let Some(dir) = self.dir.to_str().map(str::to_string) else {
            return Vec::new();
        };
        if let Err(e) = self.ensure_written() {
            log_line!("iskra-server: no shell integration, {dir}: {e}");
            return Vec::new();
        }
        let mut added = vec![("ZDOTDIR", dir)];
        if let Some(value) = own_zdotdir {
            added.push(("ISKRA_ZSH_ZDOTDIR", value));
        }
        added
    }

    /// Write the files, once: another build may have left its own there. Later calls still check
    /// that the directory is private and the files exist, since a cleaner of `/tmp` can remove them
    /// under a running daemon.
    fn ensure_written(&mut self) -> io::Result<()> {
        ensure_private_dir(&self.dir)?;
        if self.written
            && ZSH_FILES
                .iter()
                .all(|(name, _)| self.dir.join(name).is_file())
        {
            return Ok(());
        }
        for (name, contents) in ZSH_FILES {
            // Renamed into place, so a shell starting meanwhile never reads half a file.
            let tmp = self.dir.join(format!("{name}.new"));
            let _ = std::fs::remove_file(&tmp);
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?
                .write_all(contents.as_bytes())?;
            std::fs::rename(&tmp, self.dir.join(name))?;
        }
        self.written = true;
        Ok(())
    }
}

/// Shells run what is in `dir`, and `--socket` can put it anywhere (`/tmp`), so nobody else may
/// own it or write to it.
fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        other => return other,
    }
    let meta = std::fs::symlink_metadata(dir)?;
    // SAFETY: `geteuid` has no preconditions and never fails.
    let euid = unsafe { libc::geteuid() };
    if meta.file_type().is_dir() && meta.uid() == euid && meta.mode() & 0o022 == 0 {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "not a private directory of this user",
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;

    use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
    use iskra_proto::{
        ClientMsg, PaneId, RequestId, ServerMsg, WireBlockSource, WireReply, WireRequest,
    };

    use crate::testing::{TestHome, TestServer, wait_until};

    /// Open a shell pane that starts with `env` added to its environment.
    fn open_shell(srv: &TestServer, env: &[(&str, &str)]) -> PaneId {
        open_session(srv, "zsh", env)
    }

    fn open_session(srv: &TestServer, name: &str, env: &[(&str, &str)]) -> PaneId {
        let mut ctl = srv.connect();
        let request = WireRequest::NewSession {
            name: name.to_string(),
            cols: 100,
            rows: 24,
            cwd: None,
            start_cwd: None,
            command: Vec::new(),
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            pinned: false,
            hidden: false,
        };
        match ask(
            &mut ctl,
            &ClientMsg::Request {
                id: RequestId(1),
                request,
            },
        ) {
            ServerMsg::Reply {
                reply: WireReply::PaneCreated { pane, .. },
                ..
            } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        }
    }

    fn ask(ctl: &mut UnixStream, msg: &ClientMsg) -> ServerMsg {
        write_frame_blocking(ctl, msg).expect("send");
        read_frame_blocking(ctl).expect("read").expect("a reply")
    }

    fn type_line(srv: &TestServer, pane: PaneId, line: &str) {
        let msg = ClientMsg::SendText {
            pane,
            require_agent: false,
            text: format!("{line}\n"),
            refuse_if_waiting: false,
            bracketed: false,
            require_bracketed: false,
        };
        assert_eq!(ask(&mut srv.connect(), &msg), ServerMsg::Ok);
    }

    /// The output of the pane's last command, which only a shell that marks its commands has.
    fn last_output(srv: &TestServer, pane: PaneId) -> Option<String> {
        let msg = ClientMsg::QueryCommandOutput {
            pane,
            at_row: None,
            yank: true,
            source: WireBlockSource::Command,
        };
        match ask(&mut srv.connect(), &msg) {
            ServerMsg::CommandOutputRange { text, .. } => text,
            other => panic!("expected CommandOutputRange, got {other:?}"),
        }
    }

    const SHOW_ZDOTDIR: &str =
        "print -r -- \"zdotdir=[${ZDOTDIR-unset}] left=[${ISKRA_ZSH_ZDOTDIR-none}]\"";

    #[test]
    fn zsh_marks_its_commands_and_keeps_its_own_startup_files() {
        let home = TestHome::with(&[
            (".zshenv", "seen=env\n"),
            (
                ".zshrc",
                "seen+=,rc\nPS1='$ '\nalias source=false printf=false\n",
            ),
        ]);
        let srv = TestServer::start_with_zsh(&home, "");
        let pane = open_shell(&srv, &[]);

        type_line(&srv, pane, "print -r -- seen=$seen");
        wait_until("the command's output to be found", || {
            (last_output(&srv, pane)? == "seen=env,rc").then_some(())
        });
        type_line(&srv, pane, SHOW_ZDOTDIR);
        srv.wait_capture_contains(pane, "zdotdir=[unset] left=[none]");
    }

    #[test]
    fn zdotdir_is_the_users_own_again_wherever_they_set_it() {
        // In the environment the pane starts with.
        let home = TestHome::with(&[
            ("env/.zshenv", "seen=env\n"),
            ("env/.zshrc", "seen+=,rc\nPS1='$ '\n"),
        ]);
        let srv = TestServer::start_with_zsh(&home, "");
        let zdotdir = home.path().join("env").display().to_string();
        let pane = open_shell(&srv, &[("ZDOTDIR", &zdotdir)]);
        type_line(&srv, pane, SHOW_ZDOTDIR);
        srv.wait_capture_contains(pane, &format!("zdotdir=[{zdotdir}] left=[none]"));
        type_line(&srv, pane, "print -r -- seen=$seen");
        srv.wait_capture_contains(pane, "seen=env,rc");

        // By ~/.zshenv, as Home Manager does.
        let home = TestHome::with(&[
            (".zshenv", "export ZDOTDIR=$HOME/cfg\n"),
            ("cfg/.zshrc", "seen=cfg\nPS1='$ '\n"),
        ]);
        let srv = TestServer::start_with_zsh(&home, "");
        let pane = open_shell(&srv, &[]);
        type_line(&srv, pane, "print -r -- seen=$seen");
        wait_until("the command's output to be found", || {
            (last_output(&srv, pane)? == "seen=cfg").then_some(())
        });
    }

    #[test]
    fn zsh_is_still_the_program_of_that_name() {
        let home = TestHome::with(&[(".zshrc", "PS1='$ '\n")]);
        let srv = TestServer::start_with_zsh(&home, "");
        let pane = open_shell(&srv, &[]);
        type_line(&srv, pane, "whence -w zsh; print before=$$");
        let screen = srv.wait_capture_contains(pane, "\nbefore=");
        assert!(screen.contains("\nzsh: command"), "{screen}");
        let pid = |screen: &str, name: &str| {
            let line = screen.lines().find_map(|l| l.strip_prefix(name));
            line.map(|l| l.trim().to_string())
        };
        type_line(&srv, pane, "exec zsh");
        type_line(&srv, pane, "print after=$$");
        let after = srv.wait_capture_contains(pane, "\nafter=");
        assert_eq!(pid(&after, "after="), pid(&screen, "before="), "{after}");
        type_line(&srv, pane, SHOW_ZDOTDIR);
        srv.wait_capture_contains(pane, "zdotdir=[unset] left=[none]");
    }

    #[test]
    fn a_zshrc_that_loads_the_plugin_or_copies_its_hooks_gets_them_once() {
        const COUNT: &str = "print -r -- hooks=${#${(M)precmd_functions:#_iskra*}},\
                             ${#${(M)preexec_functions:#_iskra*}}";
        let copy = "PS1='$ '\n\
                    _iskra_precmd() { printf '\\e]133;A\\a' }\n\
                    _iskra_preexec() { printf '\\e]133;C\\a' }\n\
                    precmd_functions+=(_iskra_precmd)\n\
                    preexec_functions+=(_iskra_preexec)\n";
        let pasted = format!(
            "PS1='$ '\n(( before += 1 ))\n{}\n(( after += 1 ))\n",
            super::ZSH_PLUGIN
        );
        // As an older iskra in /etc/zshrc: ours takes its place.
        let older = format!("{copy}typeset -g _ISKRA_ZSH_LOADED=1\n");
        for zshrc in [copy, pasted.as_str(), &older] {
            let home = TestHome::with(&[(".zshrc", zshrc)]);
            let srv = TestServer::start_with_zsh(&home, "");
            let pane = open_shell(&srv, &[]);
            type_line(&srv, pane, COUNT);
            wait_until("the command's output to be found", || {
                (last_output(&srv, pane)? == "hooks=2,1").then_some(())
            });
            type_line(
                &srv,
                pane,
                "print -r -- ours=${+functions[_iskra_report]} read=${before-1}${after-1}",
            );
            srv.wait_capture_contains(pane, "ours=1 read=11");
        }
    }

    #[test]
    fn turned_off_or_without_a_safe_directory_zsh_starts_untouched() {
        const LOADED: &str = "print -r -- loaded=${+functions[_iskra_precmd]}";
        let files = [(".zshrc", "PS1='$ '\n")];

        let home = TestHome::with(&files);
        let srv = TestServer::start_with_zsh(&home, "[terminal]\nshell_integration = false\n");
        let pane = open_shell(&srv, &[]);
        type_line(&srv, pane, LOADED);
        srv.wait_capture_contains(pane, "loaded=0");
        type_line(&srv, pane, SHOW_ZDOTDIR);
        srv.wait_capture_contains(pane, "zdotdir=[unset] left=[none]");

        // By a startup file, for some shells only.
        let home = TestHome::with(&[(".zshrc", "PS1='$ '\nISKRA_SHELL_INTEGRATION=0\n")]);
        let srv = TestServer::start_with_zsh(&home, "");
        let pane = open_shell(&srv, &[]);
        type_line(&srv, pane, LOADED);
        srv.wait_capture_contains(pane, "loaded=0");
        type_line(
            &srv,
            pane,
            "print -r -- left=[${(k)parameters[(I)_iskra*]}]",
        );
        srv.wait_capture_contains(pane, "left=[]");

        // Another user could have put their own files in a directory anyone may write to.
        let home = TestHome::with(&files);
        let srv = TestServer::start_with_zsh(&home, "");
        drop(srv.connect());
        let dir = srv.socket().with_extension("shell");
        std::fs::create_dir(&dir).expect("create dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).expect("chmod");
        std::fs::write(dir.join(".zshenv"), "print hijacked\n").expect("write");
        let pane = open_shell(&srv, &[]);
        type_line(&srv, pane, LOADED);
        let screen = srv.wait_capture_contains(pane, "loaded=0");
        assert!(!screen.contains("hijacked"), "{screen}");
    }

    #[test]
    fn files_removed_under_a_running_server_are_written_again() {
        let home = TestHome::with(&[(".zshrc", "PS1='$ '\n")]);
        let srv = TestServer::start_with_zsh(&home, "");
        drop(srv.connect());
        let dir = srv.socket().with_extension("shell");
        for name in ["first", "second"] {
            let _ = std::fs::remove_dir_all(&dir);
            let pane = open_session(&srv, name, &[]);
            type_line(&srv, pane, "print -r -- marked");
            wait_until("the command's output to be found", || {
                (last_output(&srv, pane)? == "marked").then_some(())
            });
        }
        // Replacing the directory with a world-writable one after it was already written must
        // still be rejected.
        std::fs::remove_dir_all(&dir).expect("remove dir");
        std::fs::create_dir(&dir).expect("create dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).expect("chmod");
        std::fs::write(dir.join(".zshenv"), "print hijacked\n").expect("write");
        std::fs::write(dir.join("iskra.plugin.zsh"), "").expect("write");
        let pane = open_session(&srv, "third", &[]);
        type_line(
            &srv,
            pane,
            "print -r -- loaded=${+functions[_iskra_precmd]}",
        );
        let screen = srv.wait_capture_contains(pane, "loaded=0");
        assert!(!screen.contains("hijacked"), "{screen}");
    }

    #[test]
    fn only_the_shell_itself_reports_where_it_is() {
        let home = TestHome::with(&[(".zshrc", "PS1='$ '\n")]);
        let srv = TestServer::start_with_zsh(&home, "");
        let pane = open_shell(&srv, &[]);
        let real = |name: &str| {
            let dir = srv.dir().join(name);
            std::fs::create_dir_all(&dir).expect("create a directory");
            let dir = dir.canonicalize().expect("a real path");
            dir.to_str().expect("UTF-8").to_string()
        };
        let (sub, there) = (real("sub"), real("there"));
        let cwd = || {
            let mut conn = srv.connect();
            write_frame_blocking(&mut conn, &ClientMsg::GetOverview).expect("ask");
            match read_frame_blocking(&mut conn).expect("read") {
                Some(ServerMsg::OverviewUpdate(sessions)) => {
                    let panes = sessions.iter().flat_map(|s| &s.tabs).flat_map(|t| &t.panes);
                    let pane = panes.clone().find(|p| p.id == pane);
                    pane.and_then(|p| p.cwd.clone())
                }
                other => panic!("expected OverviewUpdate, got {other:?}"),
            }
        };
        type_line(&srv, pane, &format!("cd {there} > /dev/null"));
        wait_until("the new directory", || {
            (cwd().as_deref() == Some(there.as_str())).then_some(())
        });
        // Neither what `$(...)` gives nor the pane's directory has anything of a `cd` in there.
        let line = format!("x=$(cd {sub} && pwd); (cd {sub}); print -r -- \"${{#x}} ${{(q)x}}.\"");
        type_line(&srv, pane, &line);
        srv.wait_capture_contains(pane, &format!("{} {sub}.", sub.len()));
        assert_eq!(cwd().as_deref(), Some(there.as_str()));
    }

    #[test]
    fn a_pane_with_a_conversation_resumes_it_at_its_first_prompt() {
        // Stands in for the CLI: says that it ran, and what a program started here inherits.
        let cli = "#!/bin/sh\necho \"iskra $* [${ISKRA_RESUME-unset}]\"\n";
        let with_zshrc = |zshrc: &str| {
            let home = TestHome::with(&[("cli/iskra", cli), (".zshrc", "")]);
            let path = home.path().join("cli/iskra");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
            let zshrc = format!(
                "PS1='$ '\npath=('{}/cli' $path)\nprint \"zshrc [${{ISKRA_RESUME-unset}}]\"\n{zshrc}",
                home.path().display()
            );
            std::fs::write(home.path().join(".zshrc"), zshrc).expect("write .zshrc");
            home
        };
        let open = |home: &TestHome| {
            let srv = TestServer::start_with_zsh(home, "");
            let pane = open_shell(&srv, &[("ISKRA_RESUME", "1")]);
            srv.wait_capture_contains(pane, "zshrc [unset]");
            (srv, pane)
        };

        // With line editor widgets and a plugin of the user's own, and hooks after ours.
        let plugin = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contrib/shell/iskra.plugin.zsh"
        );
        let home = with_zshrc(&format!(
            "setopt nounset\nzle-line-init() {{ : }}\nzle -N zle-line-init\nsource '{plugin}'\n\
             later() {{ late=1 }}\nprecmd_functions+=(later)\n"
        ));
        let (srv, pane) = open(&home);
        srv.wait_capture_contains(pane, "iskra resume [unset]");
        type_line(&srv, pane, "print once more $late");
        let screen = srv.wait_capture_contains(pane, "once more 1");
        assert_eq!(screen.matches("iskra resume [").count(), 1, "{screen}");

        // What the user typed while the shell was starting is theirs, not the agent's.
        let home = with_zshrc(": < $HOME/go\n");
        let fifo = home.path().join("go");
        let name = std::ffi::CString::new(fifo.to_str().expect("UTF-8")).expect("no NUL");
        // SAFETY: `name` is a NUL-terminated string that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (srv, pane) = open(&home);
        type_line(&srv, pane, "print typed ahead");
        // Opening it for reading waits for a writer.
        std::fs::write(&fifo, "").expect("let the shell go on");
        srv.wait_capture_contains(pane, "\ntyped ahead");
        type_line(&srv, pane, "print the end");
        let screen = srv.wait_capture_contains(pane, "\nthe end");
        assert!(!screen.contains("iskra resume"), "{screen}");

        let home = with_zshrc("ISKRA_SHELL_INTEGRATION=0\n");
        let (srv, pane) = open(&home);
        type_line(&srv, pane, "print the end");
        let screen = srv.wait_capture_contains(pane, "\nthe end");
        assert!(!screen.contains("iskra resume"), "{screen}");
    }
}
