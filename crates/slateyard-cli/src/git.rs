//! Locate the Git repository around a directory.

use std::path::{Path, PathBuf};
use std::process::Command;

use slateyard_model::ErrorCode;

use crate::error::CliError;

/// Repository identity registered on a board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRepo {
    /// Main checkout root, or the current worktree root when there is no main checkout.
    pub root: PathBuf,
    /// Canonical Git common directory, shared by all worktrees.
    pub common_dir: PathBuf,
}

/// Return the repository containing `cwd`, or `None` outside any repository.
pub fn discover(cwd: &Path) -> Result<Option<GitRepo>, CliError> {
    // Only require a working `git` when there is something that looks like a repository.
    if !cwd.ancestors().any(|dir| dir.join(".git").exists()) {
        return Ok(None);
    }
    let unavailable = |message: String| CliError::new(ErrorCode::Unavailable, message);
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
        ])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .output()
        .map_err(|error| unavailable(format!("cannot run git: {error}")))?;
    if !output.status.success() {
        return Err(unavailable(format!(
            "git cannot inspect {}: {}",
            cwd.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| CliError::invalid("the repository path is not valid UTF-8"))?;
    let mut lines = text.lines();
    let (Some(toplevel), Some(common)) = (lines.next(), lines.next()) else {
        return Err(unavailable(
            "unexpected output from git rev-parse".to_owned(),
        ));
    };
    let common_dir = std::fs::canonicalize(common)
        .map_err(|error| unavailable(format!("cannot resolve {common}: {error}")))?;
    let root = match common_dir.parent() {
        Some(parent) if common_dir.file_name().is_some_and(|name| name == ".git") => {
            parent.to_path_buf()
        }
        _ => PathBuf::from(toplevel),
    };
    Ok(Some(GitRepo { root, common_dir }))
}
