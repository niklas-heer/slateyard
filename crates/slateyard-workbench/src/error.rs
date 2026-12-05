//! Structured errors for worktree and runner operations.

use std::io;
use std::path::PathBuf;

use slateyard_model::{ErrorCode, RunnerKind, WorktreeBinding};
use thiserror::Error;

/// Errors produced by `slateyard-workbench`.
#[derive(Debug, Error)]
pub enum WorkbenchError {
    /// A Git command ran and reported failure.
    #[error("git {operation} failed ({}): {stderr}", exit_label(*status))]
    Git {
        /// Short description of the Git operation.
        operation: String,
        /// Exit code, or `None` if Git was terminated by a signal.
        status: Option<i32>,
        /// Trimmed standard error output.
        stderr: String,
    },
    /// A tmux command ran and reported failure.
    #[error("tmux {operation} failed ({}): {stderr}", exit_label(*status))]
    Tmux {
        /// The tmux subcommand.
        operation: String,
        /// Exit code, or `None` if tmux was terminated by a signal.
        status: Option<i32>,
        /// Trimmed standard error output.
        stderr: String,
    },
    /// A `t3` command ran and reported failure.
    #[error("t3 {operation} failed ({}): {stderr}", exit_label(*status))]
    T3 {
        /// The `t3` subcommand.
        operation: String,
        /// Exit code, or `None` if `t3` was terminated by a signal.
        status: Option<i32>,
        /// First line of the error output.
        stderr: String,
    },
    /// A `t3` command did not finish in time and was killed.
    #[error("t3 {operation} did not finish within {seconds} s")]
    T3Timeout {
        /// The `t3` subcommand.
        operation: String,
        /// Time limit in seconds.
        seconds: u64,
    },
    /// The T3 Code thread bound to a session no longer exists.
    #[error("T3 Code thread {thread_id} no longer exists")]
    T3ThreadMissing {
        /// T3 Code thread id.
        thread_id: String,
    },
    /// An external program could not be started at all.
    #[error("could not run {program}: {source}")]
    Spawn {
        /// Program name or path.
        program: String,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// The path does not exist or is not a usable Git repository or worktree.
    #[error("no usable Git repository at {}: {detail}", path.display())]
    MissingRepository {
        /// Path that was inspected.
        path: PathBuf,
        /// Why it was rejected.
        detail: String,
    },
    /// Two paths that must belong to the same repository do not.
    #[error(
        "repository mismatch for {}: expected Git common directory {}, found {}",
        path.display(),
        expected.display(),
        actual.display()
    )]
    RepositoryMismatch {
        /// Path that was checked.
        path: PathBuf,
        /// Expected Git common directory.
        expected: PathBuf,
        /// Git common directory actually found.
        actual: PathBuf,
    },
    /// Cleanup was refused because the worktree has uncommitted or untracked files.
    #[error("refusing to remove dirty worktree {}:\n{changes}", path.display())]
    DirtyWorktree {
        /// Worktree that was preserved.
        path: PathBuf,
        /// `git status --porcelain` output.
        changes: String,
    },
    /// Cleanup was refused because the path is not strictly inside the managed root.
    #[error(
        "refusing to remove {}: not inside managed worktrees root {}",
        path.display(),
        root.display()
    )]
    OutsideManagedRoot {
        /// Canonical path that was rejected.
        path: PathBuf,
        /// Canonical managed root.
        root: PathBuf,
    },
    /// Cleanup was refused because removing the worktree would orphan commits.
    #[error(
        "refusing to remove {}: detached HEAD {head} is not reachable from any ref",
        path.display()
    )]
    UnpreservedCommits {
        /// Worktree that was preserved.
        path: PathBuf,
        /// Commit that only this worktree's `HEAD` keeps reachable.
        head: String,
    },
    /// The allocated worktree path already exists.
    #[error("worktree path already exists: {}", path.display())]
    WorktreeExists {
        /// Colliding path.
        path: PathBuf,
    },
    /// The repository's setup command failed. The new worktree is preserved.
    #[error(
        "worktree setup command {program} failed ({}) in {}: {stderr}",
        exit_label(*status),
        binding.path
    )]
    SetupFailed {
        /// First element of the setup argument vector.
        program: String,
        /// Exit code, or `None` if the command was terminated by a signal.
        status: Option<i32>,
        /// Tail of the command's standard error output.
        stderr: String,
        /// The provisioned worktree, so the caller can reconcile or clean it up.
        binding: Box<WorktreeBinding>,
    },
    /// A file system operation failed.
    #[error("could not {action} {}: {source}", path.display())]
    Io {
        /// What was being attempted.
        action: &'static str,
        /// Path involved.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// A lease proof file could not be encoded or decoded.
    #[error("invalid lease proof at {}: {source}", path.display())]
    Proof {
        /// Proof file path.
        path: PathBuf,
        /// Underlying JSON error.
        #[source]
        source: serde_json::Error,
    },
    /// `.slateyard.toml` is malformed.
    #[error("invalid repository config {}: {source}", path.display())]
    Config {
        /// Config file path.
        path: PathBuf,
        /// Underlying TOML error.
        #[source]
        source: Box<toml::de::Error>,
    },
    /// The caller supplied an unusable argument.
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// The runner backend does not offer this operation.
    #[error("runner {} does not support {operation}", runner.as_str())]
    Unsupported {
        /// Backend that was asked.
        runner: RunnerKind,
        /// Operation that is not available.
        operation: &'static str,
    },
}

impl WorkbenchError {
    /// Map this error onto the stable cross-crate [`ErrorCode`].
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::Git { .. } | Self::Tmux { .. } | Self::T3 { .. } | Self::SetupFailed { .. } => {
                ErrorCode::Internal
            }
            Self::T3Timeout { .. } => ErrorCode::Timeout,
            Self::Spawn { .. } => ErrorCode::Unavailable,
            Self::MissingRepository { .. } | Self::T3ThreadMissing { .. } => ErrorCode::NotFound,
            Self::RepositoryMismatch { .. }
            | Self::DirtyWorktree { .. }
            | Self::OutsideManagedRoot { .. }
            | Self::UnpreservedCommits { .. }
            | Self::Config { .. }
            | Self::InvalidInput(_)
            | Self::Unsupported { .. } => ErrorCode::InvalidInput,
            Self::WorktreeExists { .. } => ErrorCode::AlreadyExists,
            Self::Io { .. } | Self::Proof { .. } => ErrorCode::Io,
        }
    }

    pub(crate) fn io(action: &'static str, path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            action,
            path: path.into(),
            source,
        }
    }
}

fn exit_label(status: Option<i32>) -> String {
    status.map_or_else(
        || "terminated by signal".to_owned(),
        |code| format!("exit code {code}"),
    )
}
