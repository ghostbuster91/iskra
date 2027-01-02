//! Checks the workspace against `[workspace.metadata.architecture]` in the root `Cargo.toml`
//! (ADR-0017): every crate's direct dependencies are on its allowlist, and the crates a
//! `forbidden-transitive` entry names never show up in its tree in `Cargo.lock`.
//!
//! It lives here because this crate already owns a TOML parser; it reads files only and runs no
//! `cargo`, so it works inside the Nix build sandbox too.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::toml::{self, Table, Value};

type Graph = BTreeMap<String, BTreeSet<String>>;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The manifest minus `[[array.of.tables]]` sections (`[[bin]]`), which the config parser does not
/// support and which never hold dependencies.
fn parse_manifest(path: &Path) -> Table {
    let mut kept = String::new();
    let mut skipping = false;
    for line in read(path).lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("[[") {
            skipping = true;
        } else if trimmed.starts_with('[') {
            skipping = false;
        }
        if !skipping {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    toml::parse(&kept).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

fn table<'a>(t: &'a Table, path: &[&str]) -> Option<&'a Table> {
    path.iter()
        .try_fold(t, |t, key| t.get(*key).and_then(Value::as_table))
}

fn strings(v: &Value) -> BTreeSet<String> {
    v.as_array()
        .unwrap_or_else(|| panic!("expected an array of crate names, got {v:?}"))
        .iter()
        .map(|s| s.as_str().expect("crate name").to_string())
        .collect()
}

fn policy(root: &Table, name: &str) -> Graph {
    table(root, &["workspace", "metadata", "architecture", name])
        .map(|t| t.iter().map(|(k, v)| (k.clone(), strings(v))).collect())
        .unwrap_or_default()
}

/// Dependency names in a `[dependencies]`-style table, honouring `package = "..."` renames.
fn dep_names(t: Option<&Table>) -> BTreeSet<String> {
    t.into_iter()
        .flatten()
        .map(|(key, v)| {
            v.as_table()
                .and_then(|t| t.get("package"))
                .and_then(Value::as_str)
                .unwrap_or(key)
                .to_string()
        })
        .collect()
}

struct Member {
    normal: BTreeSet<String>,
    dev: BTreeSet<String>,
}

fn members(root: &Table) -> BTreeMap<String, Member> {
    let paths = table(root, &["workspace"])
        .and_then(|w| w.get("members"))
        .map(strings)
        .expect("[workspace] members");
    paths
        .iter()
        .map(|dir| {
            let manifest = parse_manifest(&workspace_root().join(dir).join("Cargo.toml"));
            let name = table(&manifest, &["package"])
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
                .expect("package.name")
                .to_string();
            // The top-level tables and every `[target.'cfg(..)'.*]` one: a dependency one
            // platform needs is on the same list as the rest.
            let scopes: Vec<&Table> = std::iter::once(&manifest)
                .chain(
                    table(&manifest, &["target"])
                        .into_iter()
                        .flat_map(|targets| targets.values().filter_map(Value::as_table)),
                )
                .collect();
            let names = |kind: &str| -> BTreeSet<String> {
                scopes
                    .iter()
                    .flat_map(|scope| dep_names(table(scope, &[kind])))
                    .collect()
            };
            let mut normal = names("dependencies");
            normal.extend(names("build-dependencies"));
            let dev = names("dev-dependencies");
            (name, Member { normal, dev })
        })
        .collect()
}

/// Every package in `Cargo.lock` and the names it depends on (all versions merged, which only
/// makes the check stricter).
fn lock_graph() -> Graph {
    let mut graph = Graph::new();
    let mut current: Option<String> = None;
    let mut in_deps = false;
    for line in read(&workspace_root().join("Cargo.lock")).lines() {
        let line = line.trim();
        if line == "[[package]]" {
            current = None;
            in_deps = false;
        } else if let Some(name) = line.strip_prefix("name = ") {
            let name = name.trim_matches('"').to_string();
            graph.entry(name.clone()).or_default();
            current = Some(name);
        } else if let Some(rest) = line.strip_prefix("dependencies = [") {
            if let Some(inline) = rest.strip_suffix(']') {
                if let Some(pkg) = &current {
                    for entry in inline.split(',') {
                        let dep = entry.trim().trim_matches('"');
                        if !dep.is_empty() {
                            let dep = dep.split(' ').next().unwrap_or(dep).to_string();
                            graph.entry(pkg.clone()).or_default().insert(dep);
                        }
                    }
                }
                in_deps = false;
            } else {
                in_deps = true;
            }
        } else if in_deps && line == "]" {
            in_deps = false;
        } else if in_deps && let Some(pkg) = &current {
            let dep = line.trim_end_matches(',').trim_matches('"');
            let dep = dep.split(' ').next().unwrap_or(dep).to_string();
            graph.entry(pkg.clone()).or_default().insert(dep);
        }
    }
    graph
}

fn matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => pattern == name,
    }
}

/// Whether `forbidden` names `name` and has no `!` entry that lets it through.
fn is_forbidden(forbidden: &BTreeSet<String>, name: &str) -> bool {
    let (allowed, named): (Vec<_>, Vec<_>) = forbidden
        .iter()
        .map(|p| {
            p.strip_prefix('!')
                .map_or((false, p.as_str()), |p| (true, p))
        })
        .filter(|(_, pattern)| matches(pattern, name))
        .partition(|(allowed, _)| *allowed);
    allowed.is_empty() && !named.is_empty()
}

/// The chain from `root` to the first crate in its tree that a pattern forbids.
fn forbidden_path(graph: &Graph, root: &str, forbidden: &BTreeSet<String>) -> Option<Vec<String>> {
    let mut seen = BTreeSet::new();
    let mut queue = std::collections::VecDeque::from([vec![root.to_string()]]);
    while let Some(path) = queue.pop_front() {
        let last = path.last().expect("non-empty path");
        if !seen.insert(last.clone()) {
            continue;
        }
        if path.len() > 1 && is_forbidden(forbidden, last) {
            return Some(path);
        }
        for dep in graph.get(last).into_iter().flatten() {
            let mut next = path.clone();
            next.push(dep.clone());
            queue.push_back(next);
        }
    }
    None
}

#[test]
fn direct_dependencies_are_on_each_crates_allowlist() {
    let root = parse_manifest(&workspace_root().join("Cargo.toml"));
    let allowed = policy(&root, "allowed-dependencies");
    let allowed_dev = policy(&root, "allowed-dev-dependencies");
    let members = members(&root);
    let mut violations = Vec::new();

    for name in allowed.keys().chain(allowed_dev.keys()) {
        if !members.contains_key(name) {
            violations.push(format!(
                "policy names {name}, which is not a workspace member"
            ));
        }
    }
    for (name, member) in &members {
        let Some(permitted) = allowed.get(name) else {
            violations.push(format!("{name} has no allowed-dependencies entry"));
            continue;
        };
        for dep in member.normal.difference(permitted) {
            violations.push(format!("{name} may not depend on {dep}"));
        }
        for dep in permitted.difference(&member.normal) {
            violations.push(format!(
                "{name}'s allowlist names {dep}, which it no longer uses"
            ));
        }
        let dev_permitted: BTreeSet<String> = permitted
            .union(allowed_dev.get(name).unwrap_or(&BTreeSet::new()))
            .cloned()
            .collect();
        for dep in member.dev.difference(&dev_permitted) {
            violations.push(format!("{name} may not have a dev-dependency on {dep}"));
        }
    }
    assert!(
        violations.is_empty(),
        "architecture violations (see [workspace.metadata.architecture] in Cargo.toml):\n  {}",
        violations.join("\n  ")
    );
}

#[test]
fn forbidden_crates_stay_out_of_each_dependency_tree() {
    let root = parse_manifest(&workspace_root().join("Cargo.toml"));
    let mut graph = lock_graph();
    // `Cargo.lock` merges `[dev-dependencies]` into a workspace crate's dependencies, but
    // `forbidden-transitive` governs normal/build dependencies (test-only edges are gated by
    // `allowed-dev-dependencies`).
    for (name, member) in members(&root) {
        assert!(graph.contains_key(&name), "{name} is not in Cargo.lock");
        graph.insert(name, member.normal);
    }
    let violations: Vec<String> = policy(&root, "forbidden-transitive")
        .iter()
        .filter_map(|(krate, forbidden)| {
            assert!(graph.contains_key(krate), "{krate} is not in Cargo.lock");
            forbidden_path(&graph, krate, forbidden).map(|path| path.join(" -> "))
        })
        .collect();
    assert!(
        violations.is_empty(),
        "forbidden crates reached (see forbidden-transitive in Cargo.toml):\n  {}",
        violations.join("\n  ")
    );
}

/// A panic in any of them ends every session.
#[test]
fn every_crate_in_the_daemon_denies_panics() {
    let members = members(&parse_manifest(&workspace_root().join("Cargo.toml")));
    let mut linked = BTreeSet::new();
    let mut queue = vec!["iskra-server"];
    while let Some(name) = queue.pop() {
        if let Some(member) = members.get(name)
            && linked.insert(name)
        {
            queue.extend(member.normal.iter().map(String::as_str));
        }
    }
    assert!(linked.contains("iskra-vt"), "{linked:?}");

    let roots = linked.iter().map(|name| format!("{name}/src/lib.rs"));
    for root in roots.chain(["iskra-server/src/main.rs".to_string()]) {
        let source = read(&workspace_root().join("crates").join(&root));
        let denied = source
            .split_once("#![deny(")
            .and_then(|(_, rest)| rest.split_once(")]"))
            .map_or("", |(lints, _)| lints);
        for lint in [
            "unwrap_used",
            "expect_used",
            "panic",
            "todo",
            "unimplemented",
            "unreachable",
        ] {
            assert!(
                denied.contains(&format!("clippy::{lint}")),
                "crates/{root} is part of the daemon and does not deny clippy::{lint}"
            );
        }
    }
}

#[test]
fn checker_finds_a_forbidden_crate_through_an_intermediate() {
    let graph: Graph = [
        ("iskra-server", vec!["calloop", "iskra-config"]),
        ("iskra-config", vec!["wayland-client"]),
        ("calloop", vec![]),
        ("wayland-client", vec![]),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.into_iter().map(str::to_string).collect()))
    .collect();
    let forbidden = BTreeSet::from(["wayland-*".to_string()]);
    assert_eq!(
        forbidden_path(&graph, "iskra-server", &forbidden),
        Some(vec![
            "iskra-server".to_string(),
            "iskra-config".to_string(),
            "wayland-client".to_string()
        ])
    );
    let forbidden = BTreeSet::from(["iskra-*".to_string()]);
    assert_eq!(
        forbidden_path(&graph, "iskra-config", &forbidden),
        None,
        "the root itself never matches"
    );
    let forbidden = BTreeSet::from(["iskra-*".to_string(), "!iskra-config".to_string()]);
    assert_eq!(
        forbidden_path(&graph, "iskra-server", &forbidden),
        None,
        "let through by name"
    );
    let forbidden = BTreeSet::from(["*".to_string(), "!iskra-config".to_string()]);
    assert_eq!(
        forbidden_path(&graph, "iskra-config", &forbidden),
        Some(vec![
            "iskra-config".to_string(),
            "wayland-client".to_string()
        ]),
        "and no other with it"
    );
}
