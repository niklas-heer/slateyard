//! Slateyard-side worktree admission, checked before anything is submitted.

use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::{LatchrunAlias, LatchrunError};

/// Check that a worktree satisfies an alias's repository and worktree-root binding.
///
/// Paths are canonicalized first, so symlinks and `..` cannot escape the root.
/// `git_common_dir` must be the value Git reports for `working_dir`; this
/// function compares it and does not run Git. This is a client-side check, not
/// enforcement inside Latchrun.
///
/// # Errors
/// [`LatchrunError::WorktreeBinding`] if `working_dir` is not an existing
/// absolute directory, is not strictly below a configured root, or the
/// repository does not match a configured common directory.
pub fn validate_worktree_binding(
    alias: &LatchrunAlias,
    working_dir: &Path,
    git_common_dir: Option<&Path>,
) -> Result<(), LatchrunError> {
    let working_dir = canonical_dir(
        working_dir,
        "working directory is not an existing directory",
    )?;
    if let Some(prefix) = &alias.worktree_root_prefix {
        let root = canonical_dir(
            Path::new(prefix),
            "registered worktree root is not an existing directory",
        )?;
        if working_dir == root || !working_dir.starts_with(&root) {
            return Err(LatchrunError::WorktreeBinding(
                "working directory is outside the registered worktree root",
            ));
        }
    }
    if let Some(expected) = &alias.repo_common_dir {
        let expected = canonical_dir(
            Path::new(expected),
            "registered repository is not an existing directory",
        )?;
        let actual = git_common_dir.ok_or(LatchrunError::WorktreeBinding(
            "alias requires a repository, but no Git common directory was found",
        ))?;
        if canonical_dir(actual, "Git common directory is not an existing directory")? != expected {
            return Err(LatchrunError::WorktreeBinding(
                "repository does not match the registered repository",
            ));
        }
    }
    Ok(())
}

fn canonical_dir(path: &Path, problem: &'static str) -> Result<PathBuf, LatchrunError> {
    let invalid = || LatchrunError::WorktreeBinding(problem);
    if !path.is_absolute() {
        return Err(invalid());
    }
    let canonical = fs::canonicalize(path).map_err(|_| invalid())?;
    if canonical.is_dir() {
        Ok(canonical)
    } else {
        Err(invalid())
    }
}
