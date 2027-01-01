//! Which project a directory belongs to.

use std::path::{Path, PathBuf};

/// The repository `dir` is in, by its main working tree, so that all worktrees of one repository
/// are the same project. A submodule is a project of its own. `None` outside a repository.
///
/// Reads the file system and runs no `git`.
pub fn project_of(dir: &Path) -> Option<PathBuf> {
    let root = checkout_root(dir)?;
    let project = main_worktree(&root.join(".git")).unwrap_or_else(|| root.to_path_buf());
    // git writes real paths where a shell's `$PWD` can go through a symbolic link.
    Some(project.canonicalize().unwrap_or(project))
}

/// The main checkout of the repository that `dir` is in a linked worktree of. `None` in the main
/// checkout itself, outside a repository, and when the repository is bare and has no main checkout.
///
/// Reads the file system and runs no `git`.
pub fn main_checkout_of(dir: &Path) -> Option<PathBuf> {
    main_worktree(&checkout_root(dir)?.join(".git")).filter(|main| main.join(".git").exists())
}

/// The top of the checkout `dir` is in, a linked worktree and a submodule included.
fn checkout_root(dir: &Path) -> Option<&Path> {
    if !dir.is_absolute() {
        return None;
    }
    dir.ancestors().find(|d| d.join(".git").exists())
}

/// Where a worktree's `.git` file leads. `None` for a `.git` that is a directory or a submodule's.
fn main_worktree(dot_git: &Path) -> Option<PathBuf> {
    let contents = std::fs::read_to_string(dot_git).ok()?;
    let git_dir = dot_git
        .parent()?
        .join(contents.strip_prefix("gitdir:")?.trim());
    let common = std::fs::read_to_string(git_dir.join("commondir")).ok()?;
    let common = git_dir.join(common.trim()).canonicalize().ok()?;
    if common.file_name().is_some_and(|name| name == ".git") {
        common.parent().map(Path::to_path_buf)
    } else {
        // A bare repository has only worktrees.
        Some(common)
    }
}
