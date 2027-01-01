//! Running `git`, and the questions about a repository that more than one command asks.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// `git <args>` in `cwd`: its output as text, trimmed.
pub(crate) fn git_output(cwd: &Path, args: &[&str]) -> Result<String, String> {
    git_bytes(cwd, args).map(text)
}

/// `git <args>` in `cwd`: its output as it is, for contents and `-z` lists.
pub(crate) fn git_bytes(cwd: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    run(command(cwd, args), args, None)
}

/// [`git_output`] with an index of its own, so the checkout's is not touched.
pub(crate) fn git_output_with_index(
    cwd: &Path,
    index: &Path,
    args: &[&str],
) -> Result<String, String> {
    let mut cmd = command(cwd, args);
    cmd.env("GIT_INDEX_FILE", index);
    run(cmd, args, None).map(text)
}

/// Whether `git <args>` exits with success; for commands that answer with their exit code.
pub(crate) fn git_ok(cwd: &Path, args: &[&str]) -> bool {
    command(cwd, args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn command(cwd: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(cwd);
    cmd
}

fn text(out: Vec<u8>) -> String {
    String::from_utf8_lossy(&out).trim().to_string()
}

fn run(mut cmd: Command, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let failed = |e: std::io::Error| format!("failed to run git {}: {e}", args.join(" "));
    let out = match input {
        None => cmd.output().map_err(failed)?,
        Some(input) => {
            let mut child = cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(failed)?;
            // When git stops reading early, its own message says more than the broken pipe.
            let written = child.stdin.take().map(|mut stdin| stdin.write_all(input));
            let out = child.wait_with_output().map_err(failed)?;
            if let Some(Err(e)) = written
                && out.status.success()
            {
                return Err(failed(e));
            }
            out
        }
    };
    if out.status.success() {
        return Ok(out.stdout);
    }
    // A merge conflict is reported on stdout.
    let said = [out.stderr, out.stdout].map(text);
    let said = said.iter().find(|s| !s.is_empty());
    Err(format!(
        "git {} failed: {}",
        args.join(" "),
        said.map_or("", String::as_str)
    ))
}

/// The files in which merging `branch` into `target` conflicts, without touching a checkout. None
/// as well when git cannot say: before 2.38 it has no such command.
pub(crate) fn merge_conflicts(repo: &Path, target: &str, branch: &str) -> Vec<String> {
    let args = [
        "merge-tree",
        "--write-tree",
        "--name-only",
        "--no-messages",
        "-z",
        target,
        branch,
    ];
    match command(repo, &args).output() {
        // The first entry is the tree.
        Ok(out) if out.status.code() == Some(1) => out
            .stdout
            .split(|b| *b == 0)
            .skip(1)
            .filter(|name| !name.is_empty())
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .collect(),
        _ => Vec::new(),
    }
}

/// The branch checked out in `cwd`; `None` when `HEAD` is detached.
pub(crate) fn current_branch(cwd: &Path) -> Option<String> {
    // Not `--short`, which writes `heads/x` when there is a tag `x` as well.
    git_output(cwd, &["symbolic-ref", "--quiet", "HEAD"])
        .ok()?
        .strip_prefix("refs/heads/")
        .map(str::to_string)
}

pub(crate) fn branch_exists(repo: &Path, branch: &str) -> bool {
    let name = format!("refs/heads/{branch}");
    git_ok(repo, &["show-ref", "--verify", "--quiet", &name])
}

/// The local branch `rev` names in `cwd` (`dev`, `HEAD` on `dev`), if it names one and not just a
/// commit.
pub(crate) fn local_branch(cwd: &Path, rev: &str) -> Option<String> {
    git_output(cwd, &["rev-parse", "--symbolic-full-name", rev])
        .ok()?
        .strip_prefix("refs/heads/")
        .map(str::to_string)
}

/// The top directory of the checkout `cwd` is in.
pub(crate) fn toplevel(cwd: &Path) -> Result<PathBuf, String> {
    git_output(cwd, &["rev-parse", "--show-toplevel"]).map(PathBuf::from)
}

/// The git directory of the checkout `cwd` is in. A linked worktree has its own, removed with it.
pub(crate) fn git_dir(cwd: &Path) -> Result<PathBuf, String> {
    git_output(cwd, &["rev-parse", "--absolute-git-dir"]).map(PathBuf::from)
}

/// Whether git ignores the untracked path `rel` in the checkout `dir`.
pub(crate) fn is_ignored(dir: &Path, rel: &str) -> bool {
    git_ok(dir, &["check-ignore", "-q", "--", rel])
}

fn merge_target_key(branch: &str) -> String {
    format!("branch.{branch}.iskra-base")
}

/// Remember that `branch` was made from the branch `base`: where `iskra wt merge` and the
/// `/iskra:merge` skill merge it. `git branch -d` removes the record with the branch.
pub(crate) fn record_merge_target(repo: &Path, branch: &str, base: &str) -> Result<(), String> {
    git_output(repo, &["config", "--", &merge_target_key(branch), base]).map(|_| ())
}

/// What [`record_merge_target`] recorded for `branch`.
pub(crate) fn merge_target(repo: &Path, branch: &str) -> Option<String> {
    git_output(repo, &["config", "--get", &merge_target_key(branch)])
        .ok()
        .filter(|b| !b.is_empty())
}

/// The branches made from `gone`, which was merged into `target` and deleted, merge there as well.
pub(crate) fn retarget_merges(repo: &Path, gone: &str, target: &str) {
    let all = ["config", "-z", "--get-regexp", r"^branch\..*\.iskra-base$"];
    // It fails when there are none.
    let recorded = git_bytes(repo, &all).unwrap_or_default();
    for entry in recorded.split(|b| *b == 0) {
        let entry = String::from_utf8_lossy(entry);
        let Some((key, base)) = entry.split_once('\n') else {
            continue;
        };
        let branch = key
            .strip_prefix("branch.")
            .and_then(|k| k.strip_suffix(".iskra-base"));
        if let Some(branch) = branch
            && base == gone
            && branch != target
            && let Err(e) = record_merge_target(repo, branch, target)
        {
            eprintln!("iskra: {e}; use `iskra wt merge --into {target}` for `{branch}`");
        }
    }
}

/// The branch the work of a repository ends up in: what `origin` has as its `HEAD`, else `main` or
/// `master`.
pub(crate) fn default_branch(repo: &Path) -> Option<String> {
    let origin = git_output(
        repo,
        &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    );
    origin
        .ok()
        .and_then(|r| r.strip_prefix("refs/remotes/origin/").map(str::to_string))
        .into_iter()
        .chain(["main", "master"].map(str::to_string))
        .find(|b| branch_exists(repo, b))
}

/// Whether all the commits of `branch` are in `target`.
pub(crate) fn is_ancestor(repo: &Path, branch: &str, target: &str) -> bool {
    let [branch, target] = [branch, target].map(|b| format!("refs/heads/{b}"));
    git_ok(repo, &["merge-base", "--is-ancestor", &branch, &target])
}

/// Whether the work done on `branch` is in `target`, also as a squash or as rebased commits. A
/// branch on which nothing was done yet has not been merged, though `target` has its commits.
pub(crate) fn is_merged(repo: &Path, branch: &str, target: &str) -> bool {
    let [branch_ref, target_ref] = [branch, target].map(|b| format!("refs/heads/{b}"));
    if is_ancestor(repo, branch, target) {
        let args = [
            "log",
            "-g",
            "-1",
            "--no-show-signature",
            "--format=%gs",
            &branch_ref,
            "--",
        ];
        let last = git_output(repo, &args).unwrap_or_default();
        // The branch as it was made, unless it was made from its own copy on a remote.
        return !last
            .strip_prefix("branch: Created from ")
            .is_some_and(|from| !from.ends_with(&format!("/{branch}")));
    }
    // Merging it would change nothing. Before 2.38 git cannot say.
    let args = ["merge-tree", "--write-tree", &target_ref, &branch_ref];
    let tree = git_output(repo, &["rev-parse", &format!("{target_ref}^{{tree}}")]);
    git_output(repo, &args).is_ok_and(|merged| tree == Ok(merged))
}

/// The changes to tracked files in the checkout `cwd`, staged or not, for [`apply_patch`]. The
/// options undo what the user's git config may do to `git diff`, which is meant for people.
pub(crate) fn uncommitted_patch(cwd: &Path) -> Result<Vec<u8>, String> {
    git_bytes(
        cwd,
        &[
            "diff",
            "HEAD",
            "--binary",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-relative",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--submodule=short",
            "--unified=3",
        ],
    )
}

/// Apply a patch from [`uncommitted_patch`] to the files in `cwd`, all of it or nothing.
pub(crate) fn apply_patch(cwd: &Path, patch: &[u8]) -> Result<(), String> {
    let args = ["apply", "--whitespace=nowarn", "-"];
    run(command(cwd, &args), &args, Some(patch)).map(|_| ())
}
