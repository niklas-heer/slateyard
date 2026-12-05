//! Command-line grammar.

use std::path::PathBuf;
use std::time::Duration;

use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};
use slateyard_model::{AttemptId, RequestId, RunnerKind, ThreadNumber, ThreadState};

use crate::duration::parse_duration;

/// Local coordination board for coding agents and people.
#[derive(Debug, Parser)]
#[command(name = "slateyard", version)]
pub struct Cli {
    /// Flags accepted by every command.
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Selected command.
    #[command(subcommand)]
    pub command: Command,
}

/// Flags accepted by every command.
#[derive(Debug, Args)]
pub struct GlobalArgs {
    /// Print machine-readable JSON (errors go to stderr as JSON)
    #[arg(long, global = true)]
    pub json: bool,
    /// Board name [env: `SLATEYARD_BOARD`; default: from .slateyard.toml]
    #[arg(long, global = true, value_name = "NAME")]
    pub board: Option<String>,
    /// Daemon socket path [env: `SLATEYARD_SOCKET`]
    #[arg(long, global = true, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// Actor name [env: `SLATEYARD_AGENT`]
    #[arg(long, global = true, value_name = "NAME")]
    pub agent: Option<String>,
    /// Idempotency key: repeat it when retrying the same mutation
    #[arg(long, global = true, value_name = "ID", value_parser = parse_request_id)]
    pub request_id: Option<RequestId>,
    /// Fail instead of starting the daemon when it is not running
    #[arg(long, global = true)]
    pub no_auto_start: bool,
}

/// Top-level verbs and setup nouns.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a board for this directory and write .slateyard.toml
    Init {
        /// Board name (defaults to the repository directory name)
        name: Option<String>,
        /// Default channel name
        #[arg(long, value_name = "NAME")]
        channel: Option<String>,
    },
    /// Claim a thread and get an exclusive, expiring lease
    Claim(ClaimArgs),
    /// Post a typed card to a thread
    Post(PostArgs),
    /// Extend an active lease
    Renew(RenewArgs),
    /// Give up a lease, optionally completing the thread
    Release(ReleaseArgs),
    /// Block until a matching board event arrives
    Wait(WaitArgs),
    /// Show active leases and items that need a human
    Status {
        /// Include every board
        #[arg(long)]
        all: bool,
    },
    /// Show a thread with its cards and attempts
    Show {
        /// Thread number
        #[arg(value_parser = parse_thread)]
        thread: ThreadNumber,
    },
    /// Attach this terminal to a thread's runner session
    Attach {
        /// Thread number
        #[arg(value_parser = parse_thread)]
        thread: ThreadNumber,
    },
    /// Check the daemon and its dependencies
    Doctor,
    /// Print instructions to add to a repository's AGENTS.md
    AgentGuide,
    /// Inspect boards
    #[command(subcommand)]
    Board(BoardCommand),
    /// Manage channels
    #[command(subcommand)]
    Channel(ChannelCommand),
    /// Manage threads
    #[command(subcommand)]
    Thread(ThreadCommand),
    /// Manage card schemas
    #[command(subcommand)]
    Schema(SchemaCommand),
    /// Manage the background daemon
    #[command(subcommand)]
    Daemon(DaemonCommand),
}

/// Arguments of `claim`.
#[derive(Debug, Args)]
#[command(group(ArgGroup::new("target").required(true).args(["thread", "next"])))]
pub struct ClaimArgs {
    /// Thread number to claim
    #[arg(value_parser = parse_thread)]
    pub thread: Option<ThreadNumber>,
    /// Claim the oldest open thread
    #[arg(long)]
    pub next: bool,
    /// With --next: only this channel
    #[arg(
        long,
        value_name = "NAME",
        requires = "next",
        conflicts_with = "thread"
    )]
    pub channel: Option<String>,
    /// With --next: only threads carrying this label
    #[arg(
        long,
        value_name = "LABEL",
        requires = "next",
        conflicts_with = "thread"
    )]
    pub label: Option<String>,
    /// Lease duration, for example 20m or 120s
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub ttl: Option<Duration>,
    /// Do not create a Git worktree
    #[arg(long)]
    pub no_worktree: bool,
    /// Terminal runner
    #[arg(long, value_enum, default_value_t = RunnerArg::None)]
    pub runner: RunnerArg,
    /// Commit the new worktree starts from
    #[arg(long, value_name = "COMMIT", conflicts_with = "from_attempt")]
    pub base: Option<String>,
    /// Start from the commits of an earlier attempt
    #[arg(long, value_name = "ATTEMPT_ID", value_parser = parse_attempt)]
    pub from_attempt: Option<AttemptId>,
    /// Resume your own expired attempt
    #[arg(long, conflicts_with = "next")]
    pub resume: bool,
    /// Command to launch in the runner session (requires --runner tmux)
    #[arg(last = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}

/// Arguments of `post`.
#[derive(Debug, Args)]
pub struct PostArgs {
    /// Thread number
    #[arg(value_parser = parse_thread)]
    pub thread: ThreadNumber,
    /// Card type: note, status, result, question, handoff, or a custom type
    pub card_type: String,
    /// Plain text, for note and question cards only
    #[arg(conflicts_with = "data")]
    pub text: Option<String>,
    /// Card payload as JSON
    #[arg(long, value_name = "JSON")]
    pub data: Option<String>,
    /// Lease proof: a file path or inline JSON
    #[arg(long, value_name = "PATH|JSON", conflicts_with = "no_proof")]
    pub proof: Option<String>,
    /// Do not pick up a lease proof from the worktree, for example for human replies
    #[arg(long)]
    pub no_proof: bool,
}

/// Arguments of `renew`.
#[derive(Debug, Args)]
pub struct RenewArgs {
    /// Thread number (defaults to `SLATEYARD_THREAD` or the proof's thread)
    #[arg(value_parser = parse_thread)]
    pub thread: Option<ThreadNumber>,
    /// New lease duration from now, for example 20m
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub ttl: Option<Duration>,
    /// Lease proof: a file path or inline JSON
    #[arg(long, value_name = "PATH|JSON")]
    pub proof: Option<String>,
}

/// Arguments of `release`.
#[derive(Debug, Args)]
pub struct ReleaseArgs {
    /// Thread number (defaults to `SLATEYARD_THREAD` or the proof's thread)
    #[arg(value_parser = parse_thread)]
    pub thread: Option<ThreadNumber>,
    /// Mark the thread done
    #[arg(long)]
    pub done: bool,
    /// Leave the runner session running for inspection
    #[arg(long)]
    pub keep_session: bool,
    /// Lease proof: a file path or inline JSON
    #[arg(long, value_name = "PATH|JSON")]
    pub proof: Option<String>,
}

/// Arguments of `wait`.
#[derive(Debug, Args)]
pub struct WaitArgs {
    /// Only events from this channel
    #[arg(long, value_name = "NAME")]
    pub channel: Option<String>,
    /// Only this event kind, for example thread.opened (repeatable)
    #[arg(long = "event", value_name = "KIND")]
    pub events: Vec<String>,
    /// Only events after this sequence number
    #[arg(long, value_name = "SEQ")]
    pub since: Option<u64>,
    /// Give up after this long
    #[arg(long, value_name = "DURATION", default_value = "60s", value_parser = parse_duration)]
    pub timeout: Duration,
}

/// `board` subcommands.
#[derive(Debug, Subcommand)]
pub enum BoardCommand {
    /// List boards
    List,
}

/// `channel` subcommands.
#[derive(Debug, Subcommand)]
pub enum ChannelCommand {
    /// Add a channel
    Add {
        /// Channel name
        name: String,
    },
    /// List channels
    List,
}

/// `thread` subcommands.
#[derive(Debug, Subcommand)]
pub enum ThreadCommand {
    /// Open a thread and print its number
    New {
        /// Task title
        title: String,
        /// Channel (defaults to the configured default channel)
        #[arg(long, value_name = "NAME")]
        channel: Option<String>,
        /// Label (repeatable)
        #[arg(long = "label", value_name = "LABEL")]
        labels: Vec<String>,
    },
    /// List threads
    List {
        /// Only this channel
        #[arg(long, value_name = "NAME")]
        channel: Option<String>,
        /// Only this lifecycle state
        #[arg(long, value_enum)]
        state: Option<StateArg>,
        /// Only threads carrying this label
        #[arg(long, value_name = "LABEL")]
        label: Option<String>,
    },
    /// Add a label to a thread
    Label {
        /// Thread number
        #[arg(value_parser = parse_thread)]
        thread: ThreadNumber,
        /// Label text
        label: String,
    },
    /// Remove a label from a thread
    Unlabel {
        /// Thread number
        #[arg(value_parser = parse_thread)]
        thread: ThreadNumber,
        /// Label text
        label: String,
    },
}

/// `schema` subcommands.
#[derive(Debug, Subcommand)]
pub enum SchemaCommand {
    /// Register a JSON Schema revision for a card type
    Add {
        /// Card type name
        card_type: String,
        /// JSON Schema Draft 2020-12 file
        schema_file: PathBuf,
    },
    /// List built-in and board schemas
    List,
}

/// `daemon` subcommands.
#[derive(Debug, Subcommand)]
pub enum DaemonCommand {
    /// Report whether the daemon is running (never starts it)
    Status,
    /// Stop the daemon, leaving tmux sessions running
    Stop,
    /// Write a consistent database backup
    Backup {
        /// Destination file
        destination: PathBuf,
    },
}

/// Runner choices accepted by `claim --runner`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RunnerArg {
    /// Work in the worktree yourself
    None,
    /// Launch in Slateyard's tmux server
    Tmux,
}

impl From<RunnerArg> for RunnerKind {
    fn from(value: RunnerArg) -> Self {
        match value {
            RunnerArg::None => Self::None,
            RunnerArg::Tmux => Self::Tmux,
        }
    }
}

/// Thread states accepted by `thread list --state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum StateArg {
    /// Eligible to be claimed
    Open,
    /// Complete
    Done,
    /// Cancelled
    Cancelled,
}

impl From<StateArg> for ThreadState {
    fn from(value: StateArg) -> Self {
        match value {
            StateArg::Open => Self::Open,
            StateArg::Done => Self::Done,
            StateArg::Cancelled => Self::Cancelled,
        }
    }
}

/// Parse a positive board-local thread number.
pub fn parse_thread(text: &str) -> Result<ThreadNumber, String> {
    text.parse::<u64>()
        .ok()
        .and_then(|value| ThreadNumber::new(value).ok())
        .ok_or_else(|| format!("`{text}` is not a thread number (a positive integer such as 42)"))
}

fn parse_request_id(text: &str) -> Result<RequestId, String> {
    RequestId::new(text).map_err(|error| error.to_string())
}

fn parse_attempt(text: &str) -> Result<AttemptId, String> {
    AttemptId::new(text).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn grammar_is_consistent() {
        Cli::command().debug_assert();
    }
}
