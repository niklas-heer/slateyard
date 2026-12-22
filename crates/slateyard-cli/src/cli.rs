//! Command-line grammar.

use std::path::PathBuf;
use std::time::Duration;

use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};
use slateyard_model::{AttemptId, RequestId, RunnerKind, ThreadNumber, ThreadState};

use crate::duration::{parse_duration, parse_interval};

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
    #[arg(long, alias = "project", global = true, value_name = "NAME")]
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
        /// Do not install the agent skill or touch AGENTS.md
        #[arg(long)]
        no_skill: bool,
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
    /// Show workspace statistics: threads, leases, cards, actors, automations, and daily
    /// activity (the whole workspace unless `--board` names a project)
    Stats {
        /// Days of daily activity to show (default 14, at most 90)
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=90))]
        days: Option<u32>,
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
    /// Send a message to the T3 Code agent working on a thread (`claim --runner t3`)
    Send {
        /// Thread number
        #[arg(value_parser = parse_thread)]
        thread: ThreadNumber,
        /// Message words, joined with spaces (put words starting with `-` after `--`); a
        /// single `-` reads the message from stdin
        #[arg(required = true, value_name = "MESSAGE")]
        message: Vec<String>,
    },
    /// Check the daemon and its dependencies
    Doctor,
    /// Print instructions to add to a repository's AGENTS.md
    AgentGuide,
    /// Install or print the bundled agent skill
    #[command(subcommand)]
    Skill(SkillCommand),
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
    /// Run a published Lua script and commit its changes atomically
    Run(RunArgs),
    /// Check, publish, run, and inspect Lua scripts shared across projects
    #[command(subcommand)]
    Script(ScriptCommand),
    /// Run approved scripts automatically on project events
    #[command(subcommand)]
    Hook(HookCommand),
    /// Emit `schedule.tick` events on an interval or cron, optionally running a script on
    /// every project or as a read-only workspace digest
    #[command(subcommand)]
    Schedule(ScheduleCommand),
    /// Run an approved Latchrun alias as the lease holder (status only, never output)
    Exec(ExecArgs),
    /// Manage Latchrun aliases and inspect Latchrun sessions
    #[command(subcommand)]
    Latchrun(LatchrunCommand),
    /// Open the desktop board (`slateyard-ui`) in the background
    Ui,
    /// Manage the background daemon
    #[command(subcommand)]
    Daemon(DaemonCommand),
}

/// `skill` subcommands.
#[derive(Debug, Subcommand)]
pub enum SkillCommand {
    /// Install the skill for this repository, or for your user with --global
    Install(SkillInstallArgs),
    /// Print the bundled SKILL.md
    Show,
}

/// Arguments of `skill install`.
#[derive(Debug, Args)]
pub struct SkillInstallArgs {
    /// Install under your home directory instead of this repository
    #[arg(long)]
    pub global: bool,
    /// Leave AGENTS.md alone (--global never touches it)
    #[arg(long)]
    pub no_agents_md: bool,
    /// Report what would be written without writing it
    #[arg(long)]
    pub dry_run: bool,
}

/// Arguments of `exec`.
#[derive(Debug, Args)]
pub struct ExecArgs {
    /// Alias to run, as listed by `slateyard latchrun alias list`
    pub alias: String,
    /// Thread number (defaults to `SLATEYARD_THREAD` or the proof's thread)
    #[arg(value_parser = parse_thread)]
    pub thread: Option<ThreadNumber>,
    /// Lease proof: a file path or inline JSON
    #[arg(long, value_name = "PATH|JSON")]
    pub proof: Option<String>,
}

/// `latchrun` subcommands.
#[derive(Debug, Subcommand)]
pub enum LatchrunCommand {
    /// Manage the commands agents may run through Latchrun
    #[command(subcommand)]
    Alias(LatchrunAliasCommand),
    /// List the sessions of the local Latchrun service
    Sessions,
}

/// `latchrun alias` subcommands.
#[derive(Debug, Subcommand)]
pub enum LatchrunAliasCommand {
    /// Approve one exact command in one Latchrun session under a name
    Add {
        /// Alias name agents pass to `slateyard exec`
        name: String,
        /// Latchrun session name or ID
        #[arg(long, value_name = "SESSION")]
        session: String,
        /// Only allow worktrees inside this directory
        #[arg(long, value_name = "PATH")]
        worktree_root: Option<PathBuf>,
        /// Exact command; the first word must be an absolute executable path
        #[arg(last = true, required = true, value_name = "ARGV")]
        argv: Vec<String>,
    },
    /// List aliases
    List,
    /// Remove an alias
    Remove {
        /// Alias name
        name: String,
    },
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
    /// With --runner t3: T3 Code provider instance, for example claudeAgent or codex
    #[arg(long, value_name = "PROVIDER")]
    pub t3_provider: Option<String>,
    /// With --runner t3: model slug, for example claude-opus-5-5
    #[arg(long, value_name = "MODEL")]
    pub t3_model: Option<String>,
    /// With --runner t3: model option as ID=VALUE, for example effort=high (repeatable;
    /// needs --t3-provider and --t3-model)
    #[arg(long, value_name = "ID=VALUE")]
    pub t3_option: Vec<String>,
    /// With --runner tmux: the command to launch. With --runner t3: the request for the agent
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
    /// Watch every board and fleet-wide events, ignoring the current board
    #[arg(long)]
    pub all: bool,
}

/// Arguments of `run` and `script run`.
#[derive(Debug, Args)]
pub struct RunArgs {
    /// Runnable script, optionally pinned: std.finish, review.handoff@3, local:tidy
    #[arg(value_name = "NAME[@REV]", value_parser = parse_script_ref)]
    pub script: (String, Option<u32>),
    /// Revision to run (defaults to the latest)
    #[arg(long, value_name = "N")]
    pub revision: Option<u32>,
    /// Only show the plan the script proposes; change nothing
    #[arg(long)]
    pub dry_run: bool,
    /// Script argument; integers and true/false are typed, anything else is a string
    /// (repeatable)
    #[arg(long = "arg", value_name = "KEY=VALUE", value_parser = parse_script_arg)]
    pub args: Vec<(String, serde_json::Value)>,
    /// Base argument object as JSON; --arg values override its keys
    #[arg(long, value_name = "JSON")]
    pub data: Option<String>,
    /// Lease proof: a file path or inline JSON
    #[arg(long, value_name = "PATH|JSON", conflicts_with = "no_proof")]
    pub proof: Option<String>,
    /// Do not pick up a lease proof from the worktree
    #[arg(long)]
    pub no_proof: bool,
}

/// `script` subcommands.
#[derive(Debug, Subcommand)]
pub enum ScriptCommand {
    /// Check a source file without publishing it: `StyLua` formatting, selene lints, and the
    /// form of each `require`. Only `publish` resolves and locks the required libraries.
    Check {
        /// Script name, for example review.handoff
        name: String,
        /// Lua 5.4 source file
        file: PathBuf,
        /// Rewrite the file with `StyLua` formatting first
        #[arg(long)]
        format: bool,
    },
    /// Check and publish a Lua file as the next revision of a workspace script
    Publish {
        /// Script name, for example review.handoff (`std.*` is reserved)
        name: String,
        /// Lua 5.4 source file (must be StyLua-formatted and pass selene)
        file: PathBuf,
        /// Publish a library other scripts `require` instead of a runnable script
        #[arg(long)]
        library: bool,
        /// Format the source with `StyLua` before publishing (the file is left as is)
        #[arg(long)]
        format: bool,
        /// Publish only for the current project, addressed as local:<name>
        #[arg(long)]
        project_only: bool,
    },
    /// Run a published script on the current project and commit its changes atomically
    Run(RunArgs),
    /// List the scripts the current project can run (every script outside a project)
    List {
        /// Only the current project's own local:<name> scripts
        #[arg(long)]
        project_only: bool,
    },
    /// Show a script revision and its source
    Show {
        /// Script address: a workspace name or local:<name>
        name: String,
        /// Revision (defaults to the latest)
        #[arg(long, value_name = "N")]
        revision: Option<u32>,
    },
}

/// `hook` subcommands.
#[derive(Debug, Subcommand)]
pub enum HookCommand {
    /// Run a script whenever a project event of one kind happens (on every project unless
    /// --project-only or --only)
    Add {
        /// Hook name
        name: String,
        /// Triggering event kind, for example card.posted or lease.expired
        #[arg(long = "on", value_name = "EVENT_KIND")]
        event_kind: String,
        /// Runnable script to run, optionally pinned as NAME@REVISION
        #[arg(long, value_name = "NAME[@REV]", value_parser = parse_script_ref)]
        script: (String, Option<u32>),
        /// Only card.posted events of this card type
        #[arg(long, value_name = "TYPE")]
        card_type: Option<String>,
        /// Only thread.labeled and thread.unlabeled events for this label
        #[arg(long, value_name = "LABEL")]
        label: Option<String>,
        /// Only events in this channel
        #[arg(long, value_name = "NAME")]
        channel: Option<String>,
        /// Only events of this project (repeatable; workspace hooks only)
        #[arg(long = "only", value_name = "PROJECT", conflicts_with = "project_only")]
        only: Vec<String>,
        /// Add the hook to the current project instead of the workspace
        #[arg(long)]
        project_only: bool,
    },
    /// List the hooks that apply to the current project (every hook outside a project)
    List {
        /// Only the current project's own hooks
        #[arg(long)]
        project_only: bool,
    },
    /// Enable a hook; enabling a proposed hook approves it (operators only)
    Enable(HookNameArgs),
    /// Disable a hook until it is enabled again
    Disable(HookNameArgs),
    /// Stop a hook from running for good (its run history is kept)
    Remove(HookNameArgs),
}

/// The hook a `hook enable|disable|remove` command names.
#[derive(Debug, Args)]
pub struct HookNameArgs {
    /// Hook name
    pub name: String,
    /// The hook belongs to the current project (added with --project-only)
    #[arg(long)]
    pub project_only: bool,
}

/// `schedule` subcommands.
#[derive(Debug, Subcommand)]
pub enum ScheduleCommand {
    /// Add a schedule to the project (or the workspace with --all)
    Add(ScheduleAddArgs),
    /// List schedules and their recent runs (every schedule with --all)
    List {
        /// List the schedules of every board plus the fleet-wide ones
        #[arg(long)]
        all: bool,
    },
    /// Stop a schedule from firing until it is resumed
    Pause(ScheduleNameArgs),
    /// Resume a paused schedule from the next slot after now
    Resume(ScheduleNameArgs),
    /// Remove a schedule (its run history is kept)
    Remove(ScheduleNameArgs),
}

/// Arguments of `schedule add`.
#[derive(Debug, Args)]
#[command(group(ArgGroup::new("when").required(true).args(["every", "cron"])))]
pub struct ScheduleAddArgs {
    /// Schedule name
    pub name: String,
    /// Fire on this interval: seconds or units such as 30s, 5m, 2h, 1d, 1h30m
    #[arg(long, value_name = "INTERVAL", value_parser = parse_interval)]
    pub every: Option<u64>,
    /// Fire on this 5-field cron expression, for example "0 9 * * 1-5"
    #[arg(long, value_name = "EXPR")]
    pub cron: Option<String>,
    /// Cron time zone: UTC (default), local, or an IANA name such as Europe/Berlin
    #[arg(
        long = "tz",
        value_name = "ZONE",
        requires = "cron",
        conflicts_with = "every"
    )]
    pub timezone: Option<String>,
    /// Runnable script to run on every tick, optionally pinned as NAME@REVISION
    #[arg(long, value_name = "NAME[@REV]", value_parser = parse_script_ref)]
    pub script: Option<(String, Option<u32>)>,
    /// Run the script once per project on every tick (the default with --script)
    #[arg(long, requires = "script", conflicts_with = "digest")]
    pub fanout: bool,
    /// Run the script once, read-only, across every project and keep its result (needs
    /// --all)
    #[arg(long, requires_all = ["script", "all"])]
    pub digest: bool,
    /// Workspace schedule: belong to no project; with --script it runs on every project
    #[arg(long)]
    pub all: bool,
}

/// The schedule a `schedule pause|resume|remove` command names.
#[derive(Debug, Args)]
pub struct ScheduleNameArgs {
    /// Schedule name
    pub name: String,
    /// The schedule is a workspace schedule (added with --all)
    #[arg(long)]
    pub all: bool,
}

/// Parse `NAME` or `NAME@REVISION`.
pub fn parse_script_ref(text: &str) -> Result<(String, Option<u32>), String> {
    match text.rsplit_once('@') {
        Some((name, revision)) if !name.is_empty() => revision
            .parse::<u32>()
            .ok()
            .filter(|revision| *revision > 0)
            .map(|revision| (name.to_owned(), Some(revision)))
            .ok_or_else(|| format!("invalid script revision in `{text}`: use NAME@N with N >= 1")),
        Some(_) => Err(format!("invalid script `{text}`: the name is empty")),
        None if text.is_empty() => Err("the script name is empty".to_owned()),
        None => Ok((text.to_owned(), None)),
    }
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
        /// External key: while an open thread on the board has this key, print that
        /// thread instead of opening a duplicate
        #[arg(long = "key", value_name = "KEY")]
        external_key: Option<String>,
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
        /// Only threads with this external key
        #[arg(long = "key", value_name = "KEY")]
        external_key: Option<String>,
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
    /// Cancel an open thread that nobody will finish (release a live lease first)
    Cancel {
        /// Thread number
        #[arg(value_parser = parse_thread)]
        thread: ThreadNumber,
        /// Why the thread is cancelled, recorded in the `thread.cancelled` event
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
    },
    /// Open a done or cancelled thread again
    Reopen {
        /// Thread number
        #[arg(value_parser = parse_thread)]
        thread: ThreadNumber,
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
    /// Start a T3 Code thread in the worktree
    T3,
}

impl From<RunnerArg> for RunnerKind {
    fn from(value: RunnerArg) -> Self {
        match value {
            RunnerArg::None => Self::None,
            RunnerArg::Tmux => Self::Tmux,
            RunnerArg::T3 => Self::T3,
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

/// Parse `key=value`, typing integers and booleans.
pub fn parse_script_arg(text: &str) -> Result<(String, serde_json::Value), String> {
    let (key, value) = text
        .split_once('=')
        .filter(|(key, _)| !key.is_empty())
        .ok_or_else(|| format!("`{text}` is not KEY=VALUE"))?;
    let typed = match value {
        "true" => serde_json::Value::Bool(true),
        "false" => serde_json::Value::Bool(false),
        // Only a canonical integer is typed, so `commit=0123456` keeps its leading zero.
        _ => value
            .parse::<i64>()
            .ok()
            .filter(|number| number.to_string() == value)
            .map_or_else(
                || serde_json::Value::String(value.to_owned()),
                serde_json::Value::from,
            ),
    };
    Ok((key.to_owned(), typed))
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

    #[test]
    fn script_args_are_typed() {
        let parsed = |text: &str| parse_script_arg(text).map(|(_, value)| value);
        assert_eq!(parsed("thread=1"), Ok(serde_json::json!(1)));
        assert_eq!(parsed("n=-3"), Ok(serde_json::json!(-3)));
        assert_eq!(parsed("ok=true"), Ok(serde_json::json!(true)));
        assert_eq!(parsed("ok=false"), Ok(serde_json::json!(false)));
        assert_eq!(
            parsed("summary=all done"),
            Ok(serde_json::json!("all done"))
        );
        assert_eq!(parsed("expr=a=b"), Ok(serde_json::json!("a=b")));
        assert_eq!(parsed("empty="), Ok(serde_json::json!("")));
        // Leading zeros and plus signs stay strings, so short SHAs survive intact.
        assert_eq!(parsed("commit=0123456"), Ok(serde_json::json!("0123456")));
        assert_eq!(parsed("n=+3"), Ok(serde_json::json!("+3")));
        assert_eq!(
            parse_script_arg("thread=1").map(|(key, _)| key),
            Ok("thread".to_owned())
        );
        assert!(parse_script_arg("novalue").is_err());
        assert!(parse_script_arg("=1").is_err());
    }
}
