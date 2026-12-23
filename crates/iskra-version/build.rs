//! Finds the commit being built, for `--version`. The Nix build has no `.git`, so the flake passes
//! the commit in `ISKRA_COMMIT`; a cargo build in a checkout asks git. Without either there is no
//! commit to show, and the build goes on.

use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=ISKRA_COMMIT");
    println!("cargo:rerun-if-changed=build.rs");
    let commit = match std::env::var("ISKRA_COMMIT") {
        Ok(commit) => Some(commit),
        Err(_) => commit_from_git(),
    };
    if let Some(commit) = commit.filter(|c| !c.is_empty()) {
        println!("cargo:rustc-env=ISKRA_BUILD_COMMIT={commit}");
    }
}

fn commit_from_git() -> Option<String> {
    // Sources unpacked inside some other repository are not that repository's commit.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    if !root.join(".git").exists() {
        return None;
    }
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(args)
            .output()
            .ok()?;
        let text = String::from_utf8(out.stdout).ok()?;
        out.status.success().then(|| text.trim().to_string())
    };
    // HEAD changes on a checkout, its reflog on every commit too. Cargo reruns this script on every
    // build if a file named here is missing, so name only those that exist.
    for file in ["HEAD", "logs/HEAD"] {
        if let Some(path) = git(&["rev-parse", "--git-path", file]) {
            let path = root.join(path);
            if path.exists() {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
    git(&["rev-parse", "--short", "HEAD"])
}
