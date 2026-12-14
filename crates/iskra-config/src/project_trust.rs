//! Content-addressed trust store for project-local `.iskra.toml` files.
//!
//! A project `.iskra.toml` can declare `[worktree] post_create` shell commands, `[layouts.*]`
//! pane commands, and `copy_files`/`symlink_files` rules. Applying it from an untrusted checkout
//! would execute arbitrary commands on `iskra wt add` / `iskra fork --wt` / `iskra layout-apply`.
//!
//! Trusted files are recorded by `(canonical_path, sha256_hex)` in
//! `$XDG_STATE_HOME/iskra/trusted-project-configs.tsv` (fallback
//! `$HOME/.local/state/iskra/trusted-project-configs.tsv`). Any edit to `.iskra.toml` changes its
//! digest and requires re-running `iskra trust`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Maximum accepted size of a project `.iskra.toml` file (1 MiB).
const MAX_PROJECT_CONFIG_BYTES: u64 = 1024 * 1024;
/// Maximum accepted size of the trust store file (4 MiB).
const MAX_TRUST_STORE_BYTES: u64 = 4 * 1024 * 1024;

/// Default location of the trust store (`$XDG_STATE_HOME/iskra/trusted-project-configs.tsv`,
/// falling back to `$HOME/.local/state/iskra/trusted-project-configs.tsv`).
pub fn default_trust_store_path() -> Result<PathBuf, String> {
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME")
        && !xdg.is_empty()
    {
        return Ok(PathBuf::from(xdg)
            .join("iskra")
            .join("trusted-project-configs.tsv"));
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return Ok(PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("iskra")
            .join("trusted-project-configs.tsv"));
    }
    Err("cannot determine trust store path: neither XDG_STATE_HOME nor HOME is set".to_string())
}

/// Read `path` if it exists and verify its canonical path + SHA-256 digest are present in the
/// user's trust store. Returns `Ok(None)` if `path` does not exist, `Ok(Some(contents))` if
/// trusted, or `Err(...)` if untrusted or unreadable.
pub fn read_trusted_project_config(path: &Path) -> Result<Option<String>, String> {
    let store = default_trust_store_path()?;
    read_trusted_project_config_with_store(path, &store)
}

fn current_uid() -> Result<u32, String> {
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .map_err(|e| format!("cannot determine current user id: {e}"))
}

/// Canonicalize `path`'s parent directory and keep `path`'s leaf filename without following a
/// symlink at the leaf.
fn canonical_leaf_location(path: &Path) -> Result<PathBuf, String> {
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("invalid project config path `{}`", path.display()))?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let canon_parent = std::fs::canonicalize(parent)
        .map_err(|e| format!("failed to canonicalize {}: {e}", parent.display()))?;
    Ok(canon_parent.join(file_name))
}

/// `O_NOFOLLOW | O_NONBLOCK` on Linux (prevents symlink swaps and FIFO open hangs).
#[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
const OPEN_NOFOLLOW_NONBLOCK: i32 = 0o100000 | 0o4000;
#[cfg(all(
    target_os = "linux",
    not(any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "mips",
        target_arch = "powerpc",
        target_arch = "powerpc64",
        target_arch = "sparc",
        target_arch = "sparc64"
    ))
))]
const OPEN_NOFOLLOW_NONBLOCK: i32 = 0o400000 | 0o4000;

/// Open and read a regular, non-symlink file capped at `max_bytes`, verifying inode identity
/// across `symlink_metadata` -> `open(O_NOFOLLOW|O_NONBLOCK)` -> `fstat` to prevent
/// symlink/FIFO/swap attacks. Returns `Ok(None)` when `path` does not exist.
fn read_regular_no_symlink(
    path: &Path,
    max_bytes: u64,
    label: &str,
) -> Result<Option<(std::fs::Metadata, String)>, String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("failed to stat {label} {}: {e}", path.display())),
    };
    if !meta.file_type().is_file() {
        return Err(format!(
            "refusing to read {label} `{}`: must be a regular file (not a symlink or special file)",
            path.display()
        ));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "linux")]
    opts.custom_flags(OPEN_NOFOLLOW_NONBLOCK);
    let file = opts
        .open(path)
        .map_err(|e| format!("failed to open {label} {}: {e}", path.display()))?;
    let fmeta = file
        .metadata()
        .map_err(|e| format!("failed to stat open {label} {}: {e}", path.display()))?;
    if !fmeta.file_type().is_file() || fmeta.dev() != meta.dev() || fmeta.ino() != meta.ino() {
        return Err(format!(
            "refusing to read {label} `{}`: file changed during open",
            path.display()
        ));
    }
    let mut buf = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read {label} {}: {e}", path.display()))?;
    if buf.len() as u64 > max_bytes {
        return Err(format!(
            "refusing to read {label} `{}`: exceeds {max_bytes}-byte limit",
            path.display()
        ));
    }
    let contents = String::from_utf8(buf)
        .map_err(|e| format!("{label} `{}` is not valid UTF-8: {e}", path.display()))?;
    Ok(Some((fmeta, contents)))
}

pub(crate) fn read_trusted_project_config_with_store(
    path: &Path,
    store_path: &Path,
) -> Result<Option<String>, String> {
    let canon = match canonical_leaf_location(path) {
        Ok(c) => c,
        Err(_)
            if std::fs::symlink_metadata(path)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let Some((_, contents)) =
        read_regular_no_symlink(&canon, MAX_PROJECT_CONFIG_BYTES, "project config")?
    else {
        return Ok(None);
    };
    let key = canon.to_str().ok_or_else(|| {
        format!(
            "project config path `{}` is not valid UTF-8",
            canon.display()
        )
    })?;
    let digest = sha256_hex(contents.as_bytes());
    let entries = load_store(store_path)?;
    if entries.get(key).is_some_and(|h| h == &digest) {
        Ok(Some(contents))
    } else {
        Err(format!(
            "refusing to load untrusted project config `{}`; inspect it and run `iskra trust {}` to allow",
            path.display(),
            path.display()
        ))
    }
}

/// Record `path`'s current contents as trusted in the default trust store.
pub fn trust_project_config(path: &Path) -> Result<PathBuf, String> {
    let store = default_trust_store_path()?;
    trust_project_config_with_store(path, &store)
}

pub(crate) fn trust_project_config_with_store(
    path: &Path,
    store_path: &Path,
) -> Result<PathBuf, String> {
    let canon = canonical_leaf_location(path)?;
    let Some((_, contents)) =
        read_regular_no_symlink(&canon, MAX_PROJECT_CONFIG_BYTES, "project config")?
    else {
        return Err(format!(
            "project config `{}` does not exist",
            path.display()
        ));
    };
    let key = canon
        .to_str()
        .ok_or_else(|| {
            format!(
                "project config path `{}` is not valid UTF-8",
                canon.display()
            )
        })?
        .to_string();
    if key.contains('\n') || key.contains('\r') || key.contains('\t') {
        return Err(format!("unsupported control character in path `{key}`"));
    }
    let digest = sha256_hex(contents.as_bytes());
    let mut entries = load_store(store_path)?;
    entries.insert(key, digest);
    save_store(store_path, &entries)?;
    Ok(canon)
}

/// Remove `path` from the default trust store. Returns `true` if an entry was removed.
pub fn untrust_project_config(path: &Path) -> Result<bool, String> {
    let store = default_trust_store_path()?;
    untrust_project_config_with_store(path, &store)
}

pub(crate) fn untrust_project_config_with_store(
    path: &Path,
    store_path: &Path,
) -> Result<bool, String> {
    let key = canonical_leaf_location(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let mut entries = load_store(store_path)?;
    let removed = entries.remove(&key).is_some();
    if removed {
        save_store(store_path, &entries)?;
    }
    Ok(removed)
}

fn load_store(store_path: &Path) -> Result<BTreeMap<String, String>, String> {
    let Some((meta, raw)) =
        read_regular_no_symlink(store_path, MAX_TRUST_STORE_BYTES, "trust store")?
    else {
        return Ok(BTreeMap::new());
    };
    let uid = current_uid()?;
    if meta.uid() != uid {
        return Err(format!(
            "trust store {} is not owned by the current user",
            store_path.display()
        ));
    }
    if (meta.mode() & 0o022) != 0 {
        return Err(format!(
            "trust store {} is group- or world-writable (mode {:04o}); chmod 0600 to use",
            store_path.display(),
            meta.mode() & 0o777
        ));
    }
    let mut out = BTreeMap::new();
    for line in raw.lines() {
        let Some((digest, path)) = line.split_once('\t') else {
            continue;
        };
        if digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()) && !path.is_empty() {
            out.insert(path.to_string(), digest.to_string());
        }
    }
    Ok(out)
}

fn save_store(store_path: &Path, entries: &BTreeMap<String, String>) -> Result<(), String> {
    let uid = current_uid()?;
    if let Some(parent) = store_path.parent()
        && !parent.as_os_str().is_empty()
    {
        if let Ok(meta) = std::fs::symlink_metadata(parent) {
            if !meta.file_type().is_dir() {
                return Err(format!(
                    "trust store parent {} must be a directory (not a symlink)",
                    parent.display()
                ));
            }
            if meta.uid() != uid {
                return Err(format!(
                    "trust store parent {} is not owned by the current user",
                    parent.display()
                ));
            }
            if (meta.mode() & 0o022) != 0 {
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                    .map_err(|e| format!("failed to tighten {}: {e}", parent.display()))?;
            }
        } else {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
        }
    }
    let pid = std::process::id();
    let (tmp, mut f) = {
        let mut created = None;
        for attempt in 0u32..64 {
            let candidate = store_path.with_extension(format!("tmp-{pid}-{attempt}"));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&candidate)
            {
                Ok(file) => {
                    created = Some((candidate, file));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(format!("failed to create {}: {e}", candidate.display()));
                }
            }
        }
        created.ok_or_else(|| {
            format!(
                "failed to create unique temporary file for {}",
                store_path.display()
            )
        })?
    };
    let write_res = (|| -> Result<(), String> {
        for (path, digest) in entries {
            writeln!(f, "{digest}\t{path}")
                .map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
        }
        f.sync_all()
            .map_err(|e| format!("failed to sync {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, store_path)
            .map_err(|e| format!("failed to update {}: {e}", store_path.display()))
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_res
}

/// FIPS 180-4 SHA-256 (zero-dependency implementation for content-addressed trust digests).
pub(crate) fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(hex, "{word:08x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn trust_store_rejects_untrusted_and_invalidates_on_edit() {
        let root = std::env::temp_dir().join(format!("iskra-trust-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let cfg = root.join(".iskra.toml");
        let store = root.join("state").join("trusted.tsv");

        // Missing .iskra.toml is allowed silently.
        assert_eq!(
            read_trusted_project_config_with_store(&cfg, &store).unwrap(),
            None
        );

        // Present but untrusted is refused.
        std::fs::write(&cfg, "[worktree]\npost_create = [\"echo hi\"]\n").unwrap();
        assert!(read_trusted_project_config_with_store(&cfg, &store).is_err());

        // Trusting allows reading exact contents.
        trust_project_config_with_store(&cfg, &store).unwrap();
        let loaded = read_trusted_project_config_with_store(&cfg, &store)
            .unwrap()
            .expect("trusted config");
        assert!(loaded.contains("echo hi"));

        // Modifying .iskra.toml immediately invalidates trust.
        std::fs::write(&cfg, "[worktree]\npost_create = [\"evil\"]\n").unwrap();
        assert!(read_trusted_project_config_with_store(&cfg, &store).is_err());

        // Re-trusting and untrusting work cleanly.
        trust_project_config_with_store(&cfg, &store).unwrap();
        assert!(untrust_project_config_with_store(&cfg, &store).unwrap());
        assert!(read_trusted_project_config_with_store(&cfg, &store).is_err());

        // Symlinked .iskra.toml pointing to a trusted repo's config must NOT inherit trust.
        trust_project_config_with_store(&cfg, &store).unwrap();
        let evil_repo = root.join("evil-repo");
        std::fs::create_dir_all(&evil_repo).unwrap();
        let evil_cfg = evil_repo.join(".iskra.toml");
        std::os::unix::fs::symlink(&cfg, &evil_cfg).unwrap();
        assert!(
            read_trusted_project_config_with_store(&evil_cfg, &store).is_err(),
            "symlinked .iskra.toml must be refused even when target is trusted"
        );
        assert!(
            trust_project_config_with_store(&evil_cfg, &store).is_err(),
            "trusting a symlinked .iskra.toml must be refused"
        );

        // Group/world-writable trust store is refused.
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o664)).unwrap();
        assert!(
            read_trusted_project_config_with_store(&cfg, &store).is_err(),
            "group-writable trust store must be refused"
        );
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_trusted_project_config_with_store(&cfg, &store).is_ok());

        let _ = std::fs::remove_dir_all(&root);
    }
}
