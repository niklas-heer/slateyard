//! Command implementations.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use slateyard_api::{Request, Response};
use slateyard_client::SlateyardClient;
use slateyard_client::paths::REPO_CONFIG_FILE;
use slateyard_model::{
    AttachSpec, ErrorCode, EventSeq, LatchrunExecResult, LeaseProof, PROGRESS_CARD_TYPES,
    RunnerOptions, ScheduleMode, ScriptKind, Thread, ThreadNumber,
};

use crate::cli::{
    BoardCommand, ChannelCommand, ClaimArgs, Cli, Command, DaemonCommand, ExecArgs, HookCommand,
    LatchrunAliasCommand, LatchrunCommand, PostArgs, ReleaseArgs, RenewArgs, RunArgs, RunnerArg,
    ScheduleAddArgs, ScheduleCommand, ScheduleNameArgs, SchemaCommand, ScriptCommand, SkillCommand,
    SkillInstallArgs, ThreadCommand, WaitArgs, parse_thread,
};
use crate::context::{BOARD_ENV, Context, THREAD_ENV, env_text};
use crate::error::CliError;
use crate::skill::{self, Scope};
use crate::{git, guide, output};

const MAX_SCHEMA_FILE_BYTES: u64 = 1024 * 1024;
/// Matches the daemon's limit on stored script sources.
const MAX_SCRIPT_FILE_BYTES: u64 = 256 * 1024;
/// Card types whose positional text becomes `{"text": ...}`.
const TEXT_CARD_TYPES: &[&str] = &["note", "question"];

/// What to print and how to exit after a command ran.
#[derive(Debug)]
pub struct Outcome {
    /// Text for stdout, without a trailing newline.
    pub stdout: String,
    /// Process exit code.
    pub exit_code: u8,
}

impl Outcome {
    const fn success(stdout: String) -> Self {
        Self {
            stdout,
            exit_code: 0,
        }
    }
}

/// Execute a parsed command line.
pub fn run(cli: Cli) -> Result<Outcome, CliError> {
    if matches!(cli.command, Command::AgentGuide) {
        return agent_guide(cli.global.json);
    }
    let context = Context::new(cli.global)?;
    match cli.command {
        Command::Init {
            name,
            channel,
            no_skill,
        } => init(&context, name, channel, !no_skill),
        Command::Skill(SkillCommand::Install(args)) => install_skill(&context, &args),
        Command::Skill(SkillCommand::Show) => show_skill(context.global.json),
        Command::Claim(args) => claim(&context, args),
        Command::Post(args) => post(&context, args),
        Command::Renew(args) => renew(&context, &args),
        Command::Release(args) => release(&context, &args),
        Command::Wait(args) => wait(&context, args),
        Command::Status { all } => status(&context, all),
        Command::Stats { days } => stats(&context, days),
        Command::Show { thread } => {
            on_board(&context, |board| Ok(Request::GetThread { board, thread }))
        }
        Command::Attach { thread } => attach(&context, thread),
        Command::Send { thread, message } => send_message(&context, thread, &message),
        Command::Doctor => doctor(&context),
        Command::AgentGuide => agent_guide(context.global.json),
        Command::Board(BoardCommand::List) => {
            let client = context.client(context.explicit_agent()?);
            send(&context, &client, Request::ListBoards)
        }
        Command::Channel(command) => channel(&context, command),
        Command::Thread(command) => thread(&context, command),
        Command::Schema(command) => schema(&context, command),
        Command::Run(args) => run_script(&context, &args),
        Command::Script(command) => script(&context, command),
        Command::Hook(command) => hook(&context, command),
        Command::Schedule(command) => schedule(&context, command),
        Command::Exec(args) => exec(&context, &args),
        Command::Latchrun(command) => latchrun(&context, command),
        Command::Ui => ui(&context),
        Command::Daemon(command) => daemon(&context, &command),
    }
}

fn render(context: &Context, response: &Response) -> Result<Outcome, CliError> {
    let text = if context.global.json {
        output::to_json(response)?
    } else {
        output::response_text(response)
    };
    Ok(Outcome::success(text))
}

fn send(
    context: &Context,
    client: &SlateyardClient,
    request: Request,
) -> Result<Outcome, CliError> {
    render(context, &client.call(request)?)
}

/// Resolve the actor and board, then send the request built for that board.
fn on_board(
    context: &Context,
    build: impl FnOnce(String) -> Result<Request, CliError>,
) -> Result<Outcome, CliError> {
    let client = context.client(context.explicit_agent()?);
    let board = context.board(&client, None)?;
    send(context, &client, build(board)?)
}

fn agent_guide(json: bool) -> Result<Outcome, CliError> {
    let text = if json {
        output::to_json(&serde_json::json!({ "guide": guide::AGENT_GUIDE }))?
    } else {
        guide::AGENT_GUIDE.trim_end().to_owned()
    };
    Ok(Outcome::success(text))
}

fn show_skill(json: bool) -> Result<Outcome, CliError> {
    let text = if json {
        output::to_json(&serde_json::json!({ "skill": skill::SKILL_MD }))?
    } else {
        skill::SKILL_MD.trim_end().to_owned()
    };
    Ok(Outcome::success(text))
}

fn install_skill(context: &Context, args: &SkillInstallArgs) -> Result<Outcome, CliError> {
    let (scope, root) = if args.global {
        (Scope::Global, skill::home_dir()?)
    } else {
        (Scope::Repo, skill::repo_root(&context.cwd))
    };
    let report = skill::plan(scope, &root, !args.no_agents_md)?.apply(args.dry_run)?;
    let text = if context.global.json {
        output::to_json(&report)?
    } else {
        report.text()
    };
    Ok(Outcome::success(text))
}

fn init(
    context: &Context,
    name: Option<String>,
    channel: Option<String>,
    with_skill: bool,
) -> Result<Outcome, CliError> {
    let requested = match (name, context.global.board.clone()) {
        (Some(name), Some(flag)) if name != flag => {
            return Err(CliError::invalid(format!(
                "conflicting board names `{name}` and --board `{flag}`"
            )));
        }
        (name, flag) => name.or(flag),
    };
    let repo = git::discover(&context.cwd)?;
    let config_path = context.cwd.join(REPO_CONFIG_FILE);
    let local = context
        .repo_config()?
        .filter(|(path, _)| *path == config_path)
        .map(|(_, config)| config);

    if let (Some(requested), Some(config)) = (&requested, &local)
        && *requested != config.board
    {
        return Err(CliError::invalid(format!(
            "{} already names board `{}`; remove it before initializing `{requested}`",
            config_path.display(),
            config.board
        )));
    }
    let directory = repo.as_ref().map_or(&context.cwd, |repo| &repo.root);
    let board = requested
        .or_else(|| local.as_ref().map(|config| config.board.clone()))
        .or_else(|| {
            directory
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
        })
        .ok_or_else(|| {
            CliError::invalid("cannot derive a board name here: run `slateyard init <name>`")
        })?;
    check_name("board", &board)?;
    let channel = channel.or_else(|| local.as_ref().and_then(|c| c.default_channel.clone()));
    if let Some(channel) = &channel {
        check_name("channel", channel)?;
    }
    let (repo_root, git_common_dir) = match &repo {
        Some(repo) => (
            Some(utf8_path(&repo.root)?),
            Some(utf8_path(&repo.common_dir)?),
        ),
        None => (None, None),
    };

    // Planned before the board exists, so an unusable AGENTS.md stops `init` with nothing done.
    let skill_plan = with_skill
        .then(|| skill::plan(Scope::Repo, &skill::repo_root(&context.cwd), true))
        .transpose()?;
    let client = context.client(context.explicit_agent()?);
    let response = client.call(Request::InitBoard {
        name: board,
        repo_root,
        git_common_dir,
        default_channel: channel,
    })?;
    let mut outcome = render(context, &response)?;
    if let Response::Board {
        board,
        default_channel,
    } = &response
        && local.is_none()
        && write_config(&config_path, &board.name, &default_channel.name)?
        && !context.global.json
    {
        outcome.stdout = format!("{}\nwrote {}", outcome.stdout, config_path.display());
    }
    if let Some(plan) = skill_plan
        && matches!(response, Response::Board { .. })
    {
        add_skill_report(context, &response, plan, &mut outcome)?;
    }
    Ok(outcome)
}

/// Install the skill for `init` and add what happened to its output.
fn add_skill_report(
    context: &Context,
    response: &Response,
    plan: skill::Plan,
    outcome: &mut Outcome,
) -> Result<(), CliError> {
    let report = plan.apply(false).map_err(|error| {
        CliError::new(
            ErrorCode::Io,
            format!(
                "the board is ready, but the agent skill is not installed: {}",
                error.api().message
            ),
        )
    })?;
    if context.global.json {
        let mut value = serde_json::json!(response);
        if let Some(object) = value.as_object_mut() {
            object.insert("skill".to_owned(), serde_json::json!(report));
        }
        outcome.stdout = value.to_string();
    } else {
        outcome.stdout.push_str(&report.changes_text());
    }
    Ok(())
}

/// Names end up in `.slateyard.toml` and in terminal output.
fn check_name(what: &str, name: &str) -> Result<(), CliError> {
    if name.trim().is_empty() || name.chars().any(char::is_control) {
        return Err(CliError::invalid(format!(
            "{what} names must be non-empty and free of control characters"
        )));
    }
    Ok(())
}

/// Create the repository configuration. Returns `false` if a file appeared in the meantime.
fn write_config(path: &Path, board: &str, channel: &str) -> Result<bool, CliError> {
    // For strings without control characters, JSON quoting is also a valid TOML basic string.
    check_name("board", board)?;
    check_name("channel", channel)?;
    let text = format!(
        "board = {}\ndefault_channel = {}\n",
        output::to_json(&board)?,
        output::to_json(&channel)?
    );
    let written = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .and_then(|mut file| file.write_all(text.as_bytes()));
    match written {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(CliError::new(
            ErrorCode::Io,
            format!(
                "the board is ready, but {} cannot be written: {error}",
                path.display()
            ),
        )),
    }
}

fn claim(context: &Context, args: ClaimArgs) -> Result<Outcome, CliError> {
    let actor = context.explicit_agent()?.ok_or_else(|| {
        CliError::invalid(
            "claim needs an explicit actor: pass --agent <name> or set SLATEYARD_AGENT",
        )
    })?;
    if args.runner == RunnerArg::None && !args.command.is_empty() {
        return Err(CliError::invalid(
            "a command after `--` needs a runner to launch it: add --runner tmux or --runner t3",
        ));
    }
    let runner_options = t3_options(&args)?;
    let client = context.client(Some(actor.clone()));
    let board = context.board(&client, None)?;
    send(
        context,
        &client,
        Request::ClaimThread {
            board,
            thread: args.thread,
            channel: args.channel,
            label: args.label,
            actor,
            ttl_secs: args.ttl.map(|ttl| ttl.as_secs()),
            worktree: !args.no_worktree,
            runner: args.runner.into(),
            command: args.command,
            runner_options,
            base_commit: args.base,
            from_attempt: args.from_attempt,
            resume: args.resume,
        },
    )
}

/// The `--t3-*` flags, which only `--runner t3` accepts.
fn t3_options(args: &ClaimArgs) -> Result<RunnerOptions, CliError> {
    let options = RunnerOptions {
        provider: args.t3_provider.clone(),
        model: args.t3_model.clone(),
        options: args.t3_option.clone(),
    };
    if options.is_empty() {
        return Ok(options);
    }
    if args.runner != RunnerArg::T3 {
        return Err(CliError::invalid(
            "--t3-provider, --t3-model, and --t3-option need --runner t3",
        ));
    }
    if !options.options.is_empty() && (options.provider.is_none() || options.model.is_none()) {
        return Err(CliError::invalid(
            "--t3-option needs both --t3-provider and --t3-model",
        ));
    }
    if let Some(bad) = options
        .options
        .iter()
        .find(|option| option.split_once('=').is_none_or(|(id, _)| id.is_empty()))
    {
        return Err(CliError::invalid(format!(
            "--t3-option `{bad}` is not ID=VALUE, for example effort=high"
        )));
    }
    Ok(options)
}

fn send_message(
    context: &Context,
    thread: ThreadNumber,
    words: &[String],
) -> Result<Outcome, CliError> {
    let message = if words == ["-"] {
        let mut text = String::new();
        io::stdin()
            .read_to_string(&mut text)
            .map_err(|error| CliError::new(ErrorCode::Io, format!("cannot read stdin: {error}")))?;
        text
    } else {
        words.join(" ")
    };
    if message.trim().is_empty() {
        return Err(CliError::invalid("nothing to send: the message is empty"));
    }
    on_board(context, |board| {
        Ok(Request::SendSessionMessage {
            board,
            thread,
            message,
        })
    })
}

fn card_data(args: &PostArgs) -> Result<serde_json::Value, CliError> {
    if let Some(data) = &args.data {
        return serde_json::from_str(data)
            .map_err(|error| CliError::invalid(format!("--data is not valid JSON: {error}")));
    }
    match &args.text {
        Some(text) if TEXT_CARD_TYPES.contains(&args.card_type.as_str()) => {
            Ok(serde_json::json!({ "text": text }))
        }
        Some(_) => Err(CliError::invalid(format!(
            "plain text only works for note and question cards: pass --data '{{...}}' for `{}`",
            args.card_type
        ))),
        None => Err(CliError::invalid("nothing to post: pass --data '{...}'")),
    }
}

/// A proof picked up from the worktree is only attached where it plausibly applies: the same
/// thread and board, and not for an unguarded card posted under a different actor name.
fn post_proof(
    context: &Context,
    client: &SlateyardClient,
    args: &PostArgs,
    agent: Option<&str>,
) -> Result<Option<LeaseProof>, CliError> {
    if args.no_proof {
        return Ok(None);
    }
    let Some(found) = context.find_proof(args.proof.as_deref())? else {
        return Ok(None);
    };
    if !found.discovered {
        return Ok(Some(found.proof));
    }
    let progress = PROGRESS_CARD_TYPES.contains(&args.card_type.as_str());
    let same_actor = agent.is_none_or(|agent| agent == found.proof.actor);
    let applies = found.proof.thread_number == args.thread
        && (progress || same_actor)
        && context.proof_fits_board_flag(client, &found.proof)?;
    Ok(applies.then_some(found.proof))
}

fn post(context: &Context, args: PostArgs) -> Result<Outcome, CliError> {
    let data = card_data(&args)?;
    let agent = context.explicit_agent()?;
    let lookup = context.client(agent.clone());
    let proof = post_proof(context, &lookup, &args, agent.as_deref())?;
    let actor = agent.or_else(|| proof.as_ref().map(|proof| proof.actor.clone()));
    let client = context.client(actor);
    let board = context.board(&client, proof.as_ref())?;
    send(
        context,
        &client,
        Request::PostCard {
            board,
            thread: args.thread,
            card_type: args.card_type,
            data,
            proof,
        },
    )
}

/// Client, board, thread, and proof for a lease-guarded command.
struct Guarded {
    client: SlateyardClient,
    board: String,
    thread: ThreadNumber,
    proof: LeaseProof,
}

fn guarded(
    context: &Context,
    thread: Option<ThreadNumber>,
    proof: Option<&str>,
) -> Result<Guarded, CliError> {
    let found = context.find_proof(proof)?.ok_or_else(|| {
        CliError::invalid("no lease proof: run this inside the claimed worktree or pass --proof")
    })?;
    let thread = match thread {
        Some(thread) => thread,
        None => match env_text(THREAD_ENV)? {
            Some(text) => parse_thread(&text)
                .map_err(|message| CliError::invalid(format!("{THREAD_ENV}: {message}")))?,
            None => found.proof.thread_number,
        },
    };
    let agent = context.explicit_agent()?;
    let client = context.client(Some(agent.unwrap_or_else(|| found.proof.actor.clone())));
    if found.discovered {
        if found.proof.thread_number != thread {
            return Err(CliError::invalid(format!(
                "the lease proof found here belongs to thread {}, not {thread}: pass --proof",
                found.proof.thread_number
            )));
        }
        if !context.proof_fits_board_flag(&client, &found.proof)? {
            return Err(CliError::invalid(
                "the lease proof found here belongs to another board: pass --proof",
            ));
        }
    }
    let board = context.board(&client, Some(&found.proof))?;
    Ok(Guarded {
        client,
        board,
        thread,
        proof: found.proof,
    })
}

fn renew(context: &Context, args: &RenewArgs) -> Result<Outcome, CliError> {
    let lease = guarded(context, args.thread, args.proof.as_deref())?;
    send(
        context,
        &lease.client,
        Request::RenewLease {
            board: lease.board,
            thread: lease.thread,
            proof: lease.proof,
            ttl_secs: args.ttl.map(|ttl| ttl.as_secs()),
        },
    )
}

fn release(context: &Context, args: &ReleaseArgs) -> Result<Outcome, CliError> {
    let lease = guarded(context, args.thread, args.proof.as_deref())?;
    send(
        context,
        &lease.client,
        Request::ReleaseLease {
            board: lease.board,
            thread: lease.thread,
            proof: lease.proof,
            done: args.done,
            keep_session: args.keep_session,
        },
    )
}

fn wait(context: &Context, args: WaitArgs) -> Result<Outcome, CliError> {
    let timeout_ms = u64::try_from(args.timeout.as_millis())
        .map_err(|_| CliError::invalid("--timeout is too large"))?;
    if args.all && context.global.board.is_some() {
        return Err(CliError::invalid("--all and --board cannot be combined"));
    }
    let client = context.client(context.explicit_agent()?);
    // Without a board, wait matches every board and fleet-wide events.
    let board = if args.all {
        None
    } else {
        context.optional_board(&client, None)?
    };
    send(
        context,
        &client,
        Request::WaitEvent {
            board,
            channel: args.channel,
            kinds: args.events,
            since: args.since.map(EventSeq::new),
            timeout_ms,
        },
    )
}

fn status(context: &Context, all: bool) -> Result<Outcome, CliError> {
    if all && context.global.board.is_some() {
        return Err(CliError::invalid("--all and --board cannot be combined"));
    }
    let client = context.client(context.explicit_agent()?);
    // Outside any board context, status covers everything.
    let board = if all {
        None
    } else {
        context.optional_board(&client, None)?
    };
    send(context, &client, Request::Status { board })
}

/// Workspace statistics: one project when `--board` or `SLATEYARD_BOARD` names it, else the
/// whole workspace (a repository's `.slateyard.toml` does not narrow it).
fn stats(context: &Context, days: Option<u32>) -> Result<Outcome, CliError> {
    let client = context.client(context.explicit_agent()?);
    let board = match &context.global.board {
        Some(board) => Some(board.clone()),
        None => env_text(BOARD_ENV)?,
    };
    send(
        context,
        &client,
        Request::WorkspaceStats {
            boards: board.into_iter().collect(),
            days,
        },
    )
}

fn attach(context: &Context, thread: ThreadNumber) -> Result<Outcome, CliError> {
    let client = context.client(context.explicit_agent()?);
    let board = context.board(&client, None)?;
    let info = client.attach_info(&board, thread)?;
    if context.global.json {
        return Ok(Outcome::success(output::to_json(&info.attach)?));
    }
    run_attach(&info.attach)?;
    Ok(Outcome::success(String::new()))
}

/// Hand the terminal to the runner's attach command and wait for it to return.
fn run_attach(spec: &AttachSpec) -> Result<(), CliError> {
    let status = Process::new(&spec.program)
        .args(&spec.args)
        .status()
        .map_err(|error| {
            CliError::new(
                ErrorCode::Unavailable,
                format!("cannot run {}: {error}", spec.program),
            )
        })?;
    if status.success() {
        Ok(())
    } else {
        Err(CliError::new(
            ErrorCode::Unavailable,
            format!("{} exited with {status}", spec.program),
        ))
    }
}

fn doctor(context: &Context) -> Result<Outcome, CliError> {
    let client = context.client(context.explicit_agent()?);
    let response = client.call(Request::Doctor)?;
    let mut outcome = render(context, &response)?;
    if let Response::Doctor { checks } = &response
        && checks.iter().any(|check| !check.ok)
    {
        outcome.exit_code = ErrorCode::Unavailable.exit_code();
    }
    Ok(outcome)
}

fn channel(context: &Context, command: ChannelCommand) -> Result<Outcome, CliError> {
    on_board(context, |board| {
        Ok(match command {
            ChannelCommand::Add { name } => Request::CreateChannel {
                board,
                name,
                default_schema_id: None,
            },
            ChannelCommand::List => Request::ListChannels { board },
        })
    })
}

fn thread(context: &Context, command: ThreadCommand) -> Result<Outcome, CliError> {
    match command {
        ThreadCommand::New {
            title,
            channel,
            labels,
            external_key,
        } => on_board(context, |board| {
            let channel = match channel {
                Some(channel) => channel,
                None => context.default_channel(&board)?,
            };
            Ok(Request::CreateThread {
                board,
                channel,
                title,
                labels,
                external_key,
            })
        }),
        ThreadCommand::List {
            channel,
            state,
            label,
            external_key,
        } => on_board(context, |board| {
            Ok(Request::ListThreads {
                board,
                channel,
                state: state.map(Into::into),
                label,
                external_key,
            })
        }),
        ThreadCommand::Label { thread, label } => set_label(context, thread, label, true),
        ThreadCommand::Unlabel { thread, label } => set_label(context, thread, label, false),
        ThreadCommand::Cancel { thread, reason } => change_thread(
            context,
            |board| Request::CancelThread {
                board,
                thread,
                reason,
            },
            |thread| output::thread_change_text("cancelled", thread),
        ),
        ThreadCommand::Reopen { thread } => change_thread(
            context,
            |board| Request::ReopenThread { board, thread },
            |thread| output::thread_change_text("reopened", thread),
        ),
    }
}

fn set_label(
    context: &Context,
    thread: ThreadNumber,
    label: String,
    add: bool,
) -> Result<Outcome, CliError> {
    change_thread(
        context,
        |board| Request::LabelThread {
            board,
            thread,
            label,
            add,
        },
        output::labels_text,
    )
}

/// Send a change to an existing thread and confirm it with `text`.
fn change_thread(
    context: &Context,
    build: impl FnOnce(String) -> Request,
    text: impl FnOnce(&Thread) -> String,
) -> Result<Outcome, CliError> {
    let client = context.client(context.explicit_agent()?);
    let board = context.board(&client, None)?;
    let response = client.call(build(board))?;
    match &response {
        // `thread new` shares this response and prints only the number, so say what changed.
        Response::Thread { thread, .. } if !context.global.json => {
            Ok(Outcome::success(text(thread)))
        }
        _ => render(context, &response),
    }
}

fn schema(context: &Context, command: SchemaCommand) -> Result<Outcome, CliError> {
    match command {
        SchemaCommand::Add {
            card_type,
            schema_file,
        } => {
            let document = read_schema(&context.cwd.join(schema_file))?;
            on_board(context, |board| {
                Ok(Request::AddSchema {
                    board,
                    card_type,
                    schema: document,
                })
            })
        }
        SchemaCommand::List => on_board(context, |board| Ok(Request::ListSchemas { board })),
    }
}

fn read_schema(path: &Path) -> Result<serde_json::Value, CliError> {
    let bytes = read_capped(path, MAX_SCHEMA_FILE_BYTES)?;
    serde_json::from_slice(&bytes).map_err(|error| {
        CliError::invalid(format!("{} is not valid JSON: {error}", path.display()))
    })
}

/// Read a file of at most `limit` bytes.
fn read_capped(path: &Path, limit: u64) -> Result<Vec<u8>, CliError> {
    let read = || -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        fs::File::open(path)?
            .take(limit.saturating_add(1))
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let bytes = read().map_err(|error| {
        CliError::new(
            ErrorCode::Io,
            format!("cannot read {}: {error}", path.display()),
        )
    })?;
    if u64::try_from(bytes.len()).map_or(true, |length| length > limit) {
        return Err(CliError::invalid(format!(
            "{} is larger than {limit} bytes",
            path.display()
        )));
    }
    Ok(bytes)
}

fn read_script(context: &Context, file: &Path) -> Result<(PathBuf, String), CliError> {
    let path = context.cwd.join(file);
    let source = String::from_utf8(read_capped(&path, MAX_SCRIPT_FILE_BYTES)?)
        .map_err(|_| CliError::invalid(format!("{} is not UTF-8", path.display())))?;
    Ok((path, source))
}

fn script(context: &Context, command: ScriptCommand) -> Result<Outcome, CliError> {
    match command {
        ScriptCommand::Check { name, file, format } => check_script(context, &name, &file, format),
        ScriptCommand::Publish {
            name,
            file,
            library,
            format,
            project_only,
        } => {
            let (_, source) = read_script(context, &file)?;
            let kind = if library {
                ScriptKind::Library
            } else {
                ScriptKind::Runnable
            };
            let client = context.client(context.explicit_agent()?);
            let board = if project_only {
                Some(context.board(&client, None)?)
            } else {
                None
            };
            send(
                context,
                &client,
                Request::PublishScript {
                    board,
                    name,
                    kind,
                    source,
                    format,
                },
            )
        }
        ScriptCommand::Run(args) => run_script(context, &args),
        ScriptCommand::List { project_only } => {
            let client = context.client(context.explicit_agent()?);
            let board = if project_only {
                Some(context.board(&client, None)?)
            } else {
                context.optional_board(&client, None)?
            };
            let mut response = client.call(Request::ListScripts { board })?;
            if project_only && let Response::Scripts { scripts } = &mut response {
                scripts.retain(|package| package.board_id.is_some());
            }
            render(context, &response)
        }
        ScriptCommand::Show { name, revision } => {
            let client = context.client(context.explicit_agent()?);
            let board = context.optional_board(&client, None)?;
            send(
                context,
                &client,
                Request::GetScript {
                    board,
                    name,
                    revision,
                },
            )
        }
    }
}

/// `script check`: run the publish checks in the daemon; with `--format`, rewrite the file
/// with the formatted source first.
fn check_script(
    context: &Context,
    name: &str,
    file: &Path,
    format: bool,
) -> Result<Outcome, CliError> {
    let (path, source) = read_script(context, file)?;
    let client = context.client(context.explicit_agent()?);
    let response = client.call(Request::CheckScript {
        name: name.to_owned(),
        source: source.clone(),
        format,
    })?;
    let mut outcome = render(context, &response)?;
    if let Response::ScriptChecked {
        formatted: Some(formatted),
        ..
    } = &response
        && formatted != &source
    {
        std::fs::write(&path, formatted).map_err(|error| {
            CliError::invalid(format!("cannot write {}: {error}", path.display()))
        })?;
        if !context.global.json {
            outcome.stdout = format!("formatted {}\n{}", path.display(), outcome.stdout);
        }
    }
    Ok(outcome)
}

/// The script argument: `--data` as the base object, then every `--arg` on top.
fn script_args(args: &RunArgs) -> Result<serde_json::Value, CliError> {
    let mut object = match &args.data {
        Some(data) => match serde_json::from_str(data) {
            Ok(serde_json::Value::Object(object)) => object,
            Ok(other) if args.args.is_empty() => return Ok(other),
            Ok(_) => {
                return Err(CliError::invalid(
                    "--arg needs --data to be a JSON object it can add keys to",
                ));
            }
            Err(error) => {
                return Err(CliError::invalid(format!(
                    "--data is not valid JSON: {error}"
                )));
            }
        },
        None => serde_json::Map::new(),
    };
    for (key, value) in &args.args {
        object.insert(key.clone(), value.clone());
    }
    Ok(serde_json::Value::Object(object))
}

/// Like `post`: a proof picked up from the worktree is attached only for the same actor and
/// board. The daemon applies it only to mutations on the proof's own thread.
fn run_proof(
    context: &Context,
    client: &SlateyardClient,
    args: &RunArgs,
    agent: Option<&str>,
) -> Result<Option<LeaseProof>, CliError> {
    if args.no_proof {
        return Ok(None);
    }
    let Some(found) = context.find_proof(args.proof.as_deref())? else {
        return Ok(None);
    };
    if !found.discovered {
        return Ok(Some(found.proof));
    }
    let same_actor = agent.is_none_or(|agent| agent == found.proof.actor);
    let applies = same_actor && context.proof_fits_board_flag(client, &found.proof)?;
    Ok(applies.then_some(found.proof))
}

fn run_script(context: &Context, args: &RunArgs) -> Result<Outcome, CliError> {
    let input = script_args(args)?;
    let agent = context.explicit_agent()?;
    let lookup = context.client(agent.clone());
    let proof = run_proof(context, &lookup, args, agent.as_deref())?;
    let actor = agent.or_else(|| proof.as_ref().map(|proof| proof.actor.clone()));
    let client = context.client(actor);
    let board = context.board(&client, proof.as_ref())?;
    let (name, pinned) = args.script.clone();
    let revision = match (pinned, args.revision) {
        (Some(_), Some(_)) => {
            return Err(CliError::invalid(
                "pin the revision once: use NAME@REV or --revision, not both",
            ));
        }
        (pinned, flag) => pinned.or(flag),
    };
    send(
        context,
        &client,
        Request::RunScript {
            board,
            name,
            revision,
            args: input,
            proof,
            dry_run: args.dry_run,
        },
    )
}

fn hook(context: &Context, command: HookCommand) -> Result<Outcome, CliError> {
    let client = context.client(context.explicit_agent()?);
    // Workspace hooks are addressed without a project; --project-only names the current one.
    let scope = |project_only: bool| -> Result<Option<String>, CliError> {
        if project_only {
            context.board(&client, None).map(Some)
        } else {
            Ok(None)
        }
    };
    let request = match command {
        HookCommand::Add {
            name,
            event_kind,
            script: (script_name, script_revision),
            card_type,
            label,
            channel,
            only,
            project_only,
        } => Request::AddHook {
            board: scope(project_only)?,
            name,
            script_name,
            script_revision,
            event_kind,
            channel_filter: channel,
            board_filter: only,
            card_type_filter: card_type,
            label_filter: label,
        },
        HookCommand::List { project_only } => {
            let board = if project_only {
                scope(true)?
            } else {
                context.optional_board(&client, None)?
            };
            let mut response = client.call(Request::ListHooks { board })?;
            if project_only && let Response::Hooks { hooks, .. } = &mut response {
                hooks.retain(|hook| hook.board_id.is_some());
            }
            return render(context, &response);
        }
        HookCommand::Enable(args) => Request::SetHookEnabled {
            board: scope(args.project_only)?,
            name: args.name,
            enabled: true,
        },
        HookCommand::Disable(args) => Request::SetHookEnabled {
            board: scope(args.project_only)?,
            name: args.name,
            enabled: false,
        },
        HookCommand::Remove(args) => Request::RemoveHook {
            board: scope(args.project_only)?,
            name: args.name,
        },
    };
    send(context, &client, request)
}

fn schedule(context: &Context, command: ScheduleCommand) -> Result<Outcome, CliError> {
    let fleet = match &command {
        ScheduleCommand::Add(ScheduleAddArgs { all, .. })
        | ScheduleCommand::List { all }
        | ScheduleCommand::Pause(ScheduleNameArgs { all, .. })
        | ScheduleCommand::Resume(ScheduleNameArgs { all, .. })
        | ScheduleCommand::Remove(ScheduleNameArgs { all, .. }) => *all,
    };
    if fleet && context.global.board.is_some() {
        return Err(CliError::invalid("--all and --board cannot be combined"));
    }

    let client = context.client(context.explicit_agent()?);
    let request = if let ScheduleCommand::List { all } = command {
        // Outside any board context, list every schedule.
        let board = if all {
            None
        } else {
            context.optional_board(&client, None)?
        };
        Request::ListSchedules {
            all: board.is_none(),
            board,
        }
    } else {
        let board = if fleet {
            None
        } else {
            Some(context.board(&client, None)?)
        };
        match command {
            ScheduleCommand::Add(args) => {
                let (script_name, script_revision) = args.script.unzip();
                let mode = if args.digest {
                    Some(ScheduleMode::WorkspaceDigest)
                } else if args.fanout {
                    Some(ScheduleMode::ProjectFanout)
                } else {
                    None
                };
                Request::AddSchedule {
                    board,
                    name: args.name,
                    every_secs: args.every,
                    cron: args.cron,
                    timezone: args.timezone,
                    script_name,
                    script_revision: script_revision.flatten(),
                    mode,
                }
            }
            ScheduleCommand::Pause(args) => Request::SetScheduleEnabled {
                board,
                name: args.name,
                enabled: false,
            },
            ScheduleCommand::Resume(args) => Request::SetScheduleEnabled {
                board,
                name: args.name,
                enabled: true,
            },
            ScheduleCommand::Remove(args) => Request::RemoveSchedule {
                board,
                name: args.name,
            },
            ScheduleCommand::List { .. } => {
                return Err(CliError::invalid("unexpected schedule command"));
            }
        }
    };
    send(context, &client, request)
}

fn exec(context: &Context, args: &ExecArgs) -> Result<Outcome, CliError> {
    let lease = guarded(context, args.thread, args.proof.as_deref())?;
    let response = lease.client.call(Request::ExecLatchrun {
        board: lease.board,
        thread: lease.thread,
        alias: args.alias.clone(),
        proof: lease.proof,
    })?;
    let mut outcome = render(context, &response)?;
    if let Response::LatchrunExecuted {
        outcome: result, ..
    } = &response
    {
        outcome.exit_code = exec_exit_code(result);
    }
    Ok(outcome)
}

/// `exec` exits with the command's own status; a refusal or an unknown outcome exits 1.
fn exec_exit_code(result: &LatchrunExecResult) -> u8 {
    match result {
        LatchrunExecResult::Completed { exit_code } => u8::try_from(*exit_code).unwrap_or(1),
        LatchrunExecResult::PolicyDenied { .. } | LatchrunExecResult::UnknownOutcome { .. } => 1,
    }
}

fn latchrun(context: &Context, command: LatchrunCommand) -> Result<Outcome, CliError> {
    match command {
        LatchrunCommand::Sessions => {
            let client = context.client(context.explicit_agent()?);
            send(context, &client, Request::ListLatchrunSessions)
        }
        LatchrunCommand::Alias(command) => {
            let worktree_root = match &command {
                LatchrunAliasCommand::Add {
                    worktree_root: Some(root),
                    ..
                } => Some(utf8_path(&context.cwd.join(root))?),
                LatchrunAliasCommand::Add { .. }
                | LatchrunAliasCommand::List
                | LatchrunAliasCommand::Remove { .. } => None,
            };
            on_board(context, |board| {
                Ok(match command {
                    LatchrunAliasCommand::Add {
                        name,
                        session,
                        argv,
                        ..
                    } => Request::AddLatchrunAlias {
                        board,
                        name,
                        session,
                        argv,
                        worktree_root_prefix: worktree_root,
                    },
                    LatchrunAliasCommand::List => Request::ListLatchrunAliases { board },
                    LatchrunAliasCommand::Remove { name } => {
                        Request::RemoveLatchrunAlias { board, name }
                    }
                })
            })
        }
    }
}

/// File name of the desktop board executable.
const UI_BINARY: &str = "slateyard-ui";

/// The desktop board next to this executable, else the first one on `PATH`.
fn locate_ui() -> Option<std::path::PathBuf> {
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(UI_BINARY)))
        .filter(|candidate| candidate.is_file());
    sibling.or_else(|| {
        std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join(UI_BINARY))
                .find(|candidate| candidate.is_absolute() && candidate.is_file())
        })
    })
}

/// Start the desktop board detached from this terminal and return right away.
fn ui(context: &Context) -> Result<Outcome, CliError> {
    let program = locate_ui().ok_or_else(|| {
        CliError::new(
            ErrorCode::NotFound,
            format!(
                "{UI_BINARY} is not installed next to slateyard or on PATH; build it with \
                 `cargo build --release -p slateyard-ui` (needs webkit2gtk and libxdo on Linux)"
            ),
        )
    })?;
    let mut command = Process::new(&program);
    if let Some(socket) = &context.global.socket {
        command.arg("--socket").arg(context.cwd.join(socket));
    }
    if let Some(board) = &context.global.board {
        command.arg("--board").arg(board);
    }
    if let Some(agent) = context.explicit_agent()? {
        command.arg("--actor").arg(agent);
    }
    let child = command
        .current_dir(&context.cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| {
            CliError::new(
                ErrorCode::Unavailable,
                format!("cannot start {}: {error}", program.display()),
            )
        })?;
    let pid = child.id();
    // Reap the window process when it closes, without blocking this command.
    std::thread::spawn(move || {
        let mut child = child;
        let _ = child.wait();
    });
    let text = if context.global.json {
        output::to_json(&serde_json::json!({ "ui": program.display().to_string(), "pid": pid }))?
    } else {
        format!("opened {} (pid {pid})", program.display())
    };
    Ok(Outcome::success(text))
}

fn daemon(context: &Context, command: &DaemonCommand) -> Result<Outcome, CliError> {
    let actor = context.explicit_agent()?;
    match command {
        DaemonCommand::Status => {
            let client = context.client_with_auto_start(actor, false);
            let mut outcome = send(context, &client, Request::Ping)?;
            if !context.global.json {
                outcome.stdout = format!(
                    "{}\nsocket: {}",
                    outcome.stdout,
                    client.socket_path().display()
                );
            }
            Ok(outcome)
        }
        DaemonCommand::Stop => {
            let client = context.client_with_auto_start(actor, false);
            send(context, &client, Request::Shutdown)
        }
        DaemonCommand::Backup { destination } => {
            // The daemon runs elsewhere, so a relative path must be resolved here.
            let destination = utf8_path(&context.cwd.join(destination))?;
            send(
                context,
                &context.client(actor),
                Request::Backup { destination },
            )
        }
    }
}

fn utf8_path(path: &Path) -> Result<String, CliError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| CliError::invalid(format!("path is not valid UTF-8: {}", path.display())))
}
