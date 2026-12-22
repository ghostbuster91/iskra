//! Carries direnv's permission from a checkout into a worktree made from it.
//!
//! direnv allows an `.envrc` by its path and content, so a new worktree's copy starts out blocked
//! even when the user has already allowed the very same file in the checkout it came from.

use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;

/// Allow `dst`'s `.envrc` (or `.env`, where direnv loads those) if the one in `src` is allowed and
/// has the same content. Returns whether it did. Anything else, including no direnv at all, leaves
/// the decision to the user.
pub(crate) fn carry_permission(src: &Path, dst: &Path) -> Result<bool, String> {
    carry_permission_with(&|| Command::new("direnv"), src, dst)
}

fn carry_permission_with(
    direnv: &dyn Fn() -> Command,
    src: &Path,
    dst: &Path,
) -> Result<bool, String> {
    let Ok(status) = direnv()
        .args(["status", "--json"])
        .current_dir(src)
        .stdin(Stdio::null())
        .output()
    else {
        return Ok(false);
    };
    let Some(src_rc) = allowed_rc(&String::from_utf8_lossy(&status.stdout)) else {
        return Ok(false);
    };
    let src_rc = Path::new(&src_rc);
    // direnv also looks in parent directories; what it finds there is not the checkout's.
    let in_src = match (src_rc.parent().map(Path::canonicalize), src.canonicalize()) {
        (Some(Ok(dir)), Ok(src)) => dir == src,
        _ => false,
    };
    let Some(name) = src_rc.file_name().filter(|_| in_src) else {
        return Ok(false);
    };
    let dst_rc = dst.join(name);
    match (std::fs::read(src_rc), std::fs::read(&dst_rc)) {
        (Ok(a), Ok(b)) if a == b => {}
        _ => return Ok(false),
    }
    let out = direnv()
        .arg("allow")
        .arg(&dst_rc)
        .current_dir(dst)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed to run direnv allow: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "direnv allow {} failed: {}",
            dst_rc.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(true)
}

/// The file direnv would load, from `direnv status --json`, if the user has allowed it.
fn allowed_rc(status: &str) -> Option<String> {
    let status: Value = serde_json::from_str(status).ok()?;
    let rc = status.get("state")?.get("foundRC")?;
    // 0 = allowed, 1 = not allowed (yet, or since it changed), 2 = denied.
    if rc.get("allowed")?.as_u64() == Some(0) {
        rc.get("path").and_then(Value::as_str).map(str::to_string)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the real direnv against a permission store of its own.
    #[test]
    fn only_an_allowed_and_identical_envrc_is_allowed_in_the_worktree() {
        let root = std::env::temp_dir().join(format!("iskra-direnv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (src, dst) = (root.join("src"), root.join("dst"));
        for dir in [&src, &dst] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let write = |dir: &Path, text: &str| std::fs::write(dir.join(".envrc"), text).unwrap();
        let direnv = || {
            let mut c = Command::new("direnv");
            c.env("XDG_DATA_HOME", root.join("data"))
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("HOME", &root);
            c
        };
        let run = |dir: &Path, verb: &str| {
            let out = direnv().arg(verb).current_dir(dir).output().unwrap();
            assert!(out.status.success(), "direnv {verb}: {out:?}");
        };
        let is_allowed = |dir: &Path| {
            let out = direnv()
                .args(["status", "--json"])
                .current_dir(dir)
                .output()
                .unwrap();
            allowed_rc(&String::from_utf8_lossy(&out.stdout)).is_some()
        };
        let carry = || carry_permission_with(&direnv, &src, &dst).unwrap();

        // Never allowed in the source, or denied there.
        write(&src, "export A=1\n");
        write(&dst, "export A=1\n");
        assert!(!carry());
        run(&src, "deny");
        assert!(!carry());
        assert!(!is_allowed(&dst));

        // Allowed, but the worktree's branch has another `.envrc`.
        run(&src, "allow");
        write(&dst, "export A=2\n");
        assert!(!carry());
        assert!(!is_allowed(&dst));

        // Allowed and the same.
        write(&dst, "export A=1\n");
        assert!(carry());
        assert!(is_allowed(&dst));

        // An allowed `.envrc` above the checkout says nothing about the worktree's.
        write(&root, "export A=3\n");
        run(&root, "allow");
        std::fs::remove_file(src.join(".envrc")).unwrap();
        write(&dst, "export A=3\n");
        assert!(!carry());
        assert!(!is_allowed(&dst));

        // No direnv installed.
        let missing = || Command::new("iskra-no-such-direnv");
        assert_eq!(carry_permission_with(&missing, &src, &dst), Ok(false));
        let _ = std::fs::remove_dir_all(&root);
    }
}
