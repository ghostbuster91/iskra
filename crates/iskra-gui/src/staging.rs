//! Pasted or dropped content that has to become a file where the pane's programs can read it
//! ([ADR-0032](../../../docs/adr/0032-file-transfer-over-the-ssh-master.md)): files of this
//! machine for a pane on another, and an image for a pane anywhere. `iskra upload --stage`
//! copies it over the ssh master the server is reached through.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use iskra_proto::remote::{
    ENV_REMOTE, ENV_REMOTE_CONTROL, ENV_REMOTE_HOST_BIN, ENV_SSH, RemoteTarget,
};
use iskra_transfer::stage;

use crate::agent_cli::CliRunner;
use crate::pasted::{Pasted, PastedWord, join_words, shell_word, uri_words};
use crate::projects::parse_string_list;

/// The most a paste or a drop copies to another machine. A drag is easily a whole directory
/// tree by accident; `iskra upload` has no limit.
const MAX_UPLOAD_BYTES: u64 = 1024 * 1024 * 1024;

/// Put what `pasted` holds where `runner`'s server runs, and return the text to paste for it.
/// `cli` is this machine's `iskra`. Blocks for as long as the copy takes, so it runs off the
/// event loop.
pub fn stage(cli: &Path, runner: &CliRunner, pasted: Pasted) -> Result<String, String> {
    let remote = match runner {
        CliRunner::Local { .. } => None,
        CliRunner::Remote(target) => Some(target),
    };
    match pasted {
        Pasted::Text(text) => Ok(text),
        Pasted::Image(image) => {
            let dir = match remote {
                None => stage::create(),
                Some(_) => stage::create_temporary(),
            }
            .map_err(|e| format!("cannot keep the image: {e}"))?;
            let file = dir.join(format!("image.{}", image.ext));
            let path = std::fs::write(&file, &image.bytes)
                .map_err(|e| format!("cannot write {}: {e}", file.display()))
                .and_then(|()| match remote {
                    None => utf8(file),
                    Some(target) => upload(cli, target, &[file]).map(|paths| paths.concat()),
                });
            // The copy here is only kept when the pane is here too.
            if remote.is_some() || path.is_err() {
                let _ = std::fs::remove_dir_all(&dir);
            }
            path.map(|p| shell_word(&p))
        }
        Pasted::UriList(list) => {
            let words = uri_words(&list);
            let Some(target) = remote else {
                return Ok(join_words(&words));
            };
            let files: Vec<PathBuf> = words
                .iter()
                .filter_map(|word| match word {
                    PastedWord::File(path) => Some(PathBuf::from(path)),
                    PastedWord::Uri(_) => None,
                })
                .collect();
            if files.is_empty() {
                return Ok(join_words(&words));
            }
            let mut there = upload(cli, target, &files)?.into_iter();
            let words: Vec<PastedWord> = words
                .into_iter()
                .map(|word| match word {
                    // `upload` returned one path for each file.
                    PastedWord::File(path) => PastedWord::File(there.next().unwrap_or(path)),
                    uri => uri,
                })
                .collect();
            Ok(join_words(&words))
        }
    }
}

fn utf8(path: PathBuf) -> Result<String, String> {
    path.into_os_string()
        .into_string()
        .map_err(|p| format!("{}: the path is not UTF-8", Path::new(&p).display()))
}

/// Copy `files` to `target`, and return the path of each there.
fn upload(cli: &Path, target: &RemoteTarget, files: &[PathBuf]) -> Result<Vec<String>, String> {
    let out = Command::new(cli)
        .args(["upload", "--stage", "--batch", "--json", "--max-bytes"])
        .arg(MAX_UPLOAD_BYTES.to_string())
        .args(["--", &target.host])
        .args(files)
        // The master this server is reached through, whatever this process was started for.
        .env(ENV_REMOTE, &target.host)
        .env(ENV_REMOTE_CONTROL, &target.control)
        .env(ENV_SSH, &target.ssh)
        .env(ENV_REMOTE_HOST_BIN, &target.remote_bin)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run {}: {e}", cli.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let last = stderr.lines().rfind(|l| !l.trim().is_empty());
        return Err(match last {
            Some(l) => l.strip_prefix("error: ").unwrap_or(l).to_string(),
            None => format!("iskra upload failed ({})", out.status),
        });
    }
    parse_string_list(&String::from_utf8_lossy(&out.stdout), "paths")
        .filter(|paths| paths.len() == files.len())
        .ok_or_else(|| "iskra upload did not say where the files are".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_uri_list_with_no_local_files_does_not_invoke_upload() {
        let runner = CliRunner::Remote(RemoteTarget {
            host: "box".to_string(),
            control: PathBuf::from("/nonexistent/box.ctl"),
            ssh: "/nonexistent/ssh".to_string(),
            remote_bin: "iskra".to_string(),
        });
        let got = stage(
            Path::new("/nonexistent/iskra"),
            &runner,
            Pasted::UriList("https://example.org/a\r\nfile://other-host/tmp/b\r\n".to_string()),
        )
        .unwrap();
        assert_eq!(got, "https://example.org/a file://other-host/tmp/b");
    }
}
