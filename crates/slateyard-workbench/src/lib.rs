//! Per-attempt Git worktree management and pluggable session runners (tmux and T3 Code).
//!
//! Everything here performs blocking external I/O (Git, tmux, `t3`, the file system).
//! Callers must persist their intent first and never call into this crate from
//! inside a database transaction.
//!
//! All external programs are started with literal argument vectors. No input is
//! ever interpolated into a shell string.

mod error;
mod runner;
mod t3;
mod worktree;

pub use error::WorkbenchError;
pub use runner::{
    DEFAULT_TMUX_SOCKET, NoneBackend, SessionBackend, SessionStartSpec, TmuxBackend,
    tmux_session_name,
};
pub use t3::{DEFAULT_T3_PROGRAM, T3_STOP_NOTICE, T3Backend, initial_prompt as t3_initial_prompt};
pub use worktree::{
    PROOF_FILE_NAME, REPO_CONFIG_FILE_NAME, WorktreeInspection, WorktreeManager,
    WorktreeProvisionSpec,
};
