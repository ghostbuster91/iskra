//! Carries the trust of Antigravity CLI (`agy`) from a checkout into a worktree made from it.
//!
//! agy trusts a directory by its exact path, so it asks "Do you trust the contents of this
//! project?" in every new worktree, also in one inside a directory it trusts.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde_json::Value;

/// Trust `dst` if the user has trusted `src`. Returns whether it did. Anything else, including no
/// agy at all, leaves the question to agy.
pub(crate) fn carry_trust(src: &Path, dst: &Path) -> Result<bool, String> {
    let Some(home) = std::env::var_os("HOME") else {
        return Ok(false);
    };
    let settings = Path::new(&home).join(".gemini/antigravity-cli/settings.json");
    carry_trust_in(&settings, src, dst)
}

fn carry_trust_in(settings: &Path, src: &Path, dst: &Path) -> Result<bool, String> {
    // The file itself, should `settings` be a link to it.
    let Ok(settings) = settings.canonicalize() else {
        return Ok(false);
    };
    let (Ok(src), Ok(dst)) = (src.canonicalize(), dst.canonicalize()) else {
        return Ok(false);
    };
    let (Some(src), Some(dst)) = (src.to_str(), dst.to_str()) else {
        return Ok(false);
    };
    let Some(mut config) = std::fs::read_to_string(&settings)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        return Ok(false);
    };
    let Some(trusted) = config
        .get_mut("trustedWorkspaces")
        .and_then(Value::as_array_mut)
    else {
        return Ok(false);
    };
    let has = |dir: &str| trusted.iter().any(|t| t.as_str() == Some(dir));
    if !has(src) || has(dst) {
        return Ok(false);
    }
    trusted.push(dst.into());
    replace(&settings, &format!("{config:#}\n"))
        .map_err(|e| format!("cannot trust {dst} in {}: {e}", settings.display()))?;
    Ok(true)
}

/// Replace `path` in one step, so that an agy starting meanwhile never reads half of it.
fn replace(path: &Path, text: &str) -> std::io::Result<()> {
    let mode = std::fs::metadata(path)?.permissions();
    let tmp = path.with_extension(format!("json.iskra-{}", std::process::id()));
    let written = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.set_permissions(mode)?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worktree_is_trusted_when_its_source_is() {
        let root = std::env::temp_dir().join(format!("iskra-agy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = |name: &str| {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dir.canonicalize().unwrap()
        };
        let (src, other, dst) = (dir("src"), dir("other"), dir("src/worktree"));
        let settings = root.join("settings.json");
        let carry = |from: &Path| carry_trust_in(&settings, from, &dst).unwrap();

        // No agy, or one whose settings are not understood.
        assert!(!carry(&src));
        std::fs::write(&settings, "not json").unwrap();
        assert!(!carry(&src));
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), "not json");

        // The rest of the file stays as it was, in its order.
        let with = |trusted: &[&Path]| {
            let trusted: Vec<_> = trusted.iter().map(|p| format!("    {p:?}")).collect();
            format!(
                "{{\n  \"model\": \"m\",\n  \"trustedWorkspaces\": [\n{}\n  ],\n  \"a\": 1\n}}\n",
                trusted.join(",\n")
            )
        };
        std::fs::write(&settings, with(&[&src])).unwrap();
        assert!(!carry(&other), "a source the user never trusted");
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), with(&[&src]));
        assert!(carry(&src));
        let both = with(&[&src, &dst]);
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), both);
        assert!(!carry(&src), "trusted already");
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), both);

        std::fs::remove_dir_all(&root).unwrap();
    }
}
