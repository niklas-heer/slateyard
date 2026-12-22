//! The Unix-socket client: framing, timeouts, daemon auto-start, and typed methods.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use slateyard_api::{
    ApiError, DoctorCheck, PROTOCOL_VERSION, Request, RequestEnvelope, Response, ResponseEnvelope,
};
use slateyard_model::{
    Board, BoardEvent, CardSchema, Channel, ErrorCode, Hook, LatchrunAliasRecord,
    LatchrunSessionInfo, LeaseProof, RequestId, Schedule, SchemaId, ScriptKind, ScriptPackage,
    ScriptRevision, Thread, ThreadNumber, ThreadState, WorkspaceStats,
};
use thiserror::Error;

use crate::types::{
    AddHookParams, AddLatchrunAliasParams, AddScheduleParams, AttachInfo, BoardInit, CardPosted,
    ClaimParams, Claimed, CreateThreadParams, ExecLatchrunParams, FleetEventList, FleetThreadList,
    HookList, InitBoardParams, LatchrunExec, ListEventsParams, Pong, PostCardParams, Released,
    Renewed, RunScriptParams, ScheduleList, ScriptCheck, ScriptDetail, ScriptRun,
    SessionMessageSent, StatusSnapshot, ThreadCreated, ThreadDetail, ThreadFilter, ThreadList,
    WaitParams,
};

/// Largest response line the client accepts, excluding the terminating newline.
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// Claims provision worktrees and backups copy the database, so they may take longer.
const SLOW_TIMEOUT: Duration = Duration::from_mins(5);

/// Default reply limit for a Latchrun command, which may legitimately run for hours; it sits
/// just above Latchrun's own 24-hour operation limit.
const LATCHRUN_EXEC_TIMEOUT: Duration = Duration::from_mins(1442);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(3);
const STARTUP_POLL: Duration = Duration::from_millis(20);
const READ_CHUNK: usize = 64 * 1024;
const DAEMON_BINARY: &str = "slateyard-daemon";

/// Errors returned by [`SlateyardClient`] and the discovery helpers.
#[derive(Debug, Error)]
pub enum ClientError {
    /// The daemon rejected the request.
    #[error("{}", .0.message)]
    Api(ApiError),
    /// The daemon socket could not be reached.
    #[error("cannot reach the slateyard daemon at {}: {source}", path.display())]
    Connect {
        /// Socket path that was tried.
        path: PathBuf,
        /// Underlying connection error.
        source: io::Error,
    },
    /// Starting the daemon failed.
    #[error("cannot start the slateyard daemon: {0}")]
    AutoStart(String),
    /// Reading from or writing to the socket failed.
    #[error("transport error talking to the slateyard daemon: {0}")]
    Transport(#[source] io::Error),
    /// The socket read or write timed out before a complete reply arrived. The daemon may
    /// still have applied the request. Maps to [`ErrorCode::Timeout`] (CLI exit code 4).
    #[error(
        "the slateyard daemon did not reply within {0:?}; the request may still have been applied"
    )]
    ResponseTimeout(Duration),
    /// The daemon speaks a different wire protocol.
    #[error("the daemon speaks protocol version {found}, this client speaks {expected}")]
    ProtocolVersion {
        /// Version this client speaks.
        expected: u32,
        /// Version the daemon sent.
        found: u64,
    },
    /// The reply exceeded [`MAX_RESPONSE_BYTES`].
    #[error("the daemon response exceeds {0} bytes")]
    ResponseTooLarge(usize),
    /// The reply was truncated, malformed, or of the wrong kind.
    #[error("invalid daemon response: {0}")]
    InvalidResponse(String),
    /// The request could not be serialized.
    #[error("cannot encode the request: {0}")]
    Encode(#[source] serde_json::Error),
    /// A local file could not be read.
    #[error("cannot read {}: {source}", path.display())]
    ReadFile {
        /// File that could not be read.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// `.slateyard.toml` is not valid.
    #[error("invalid repository config {}: {message}", path.display())]
    InvalidConfig {
        /// Configuration file path.
        path: PathBuf,
        /// Parser message.
        message: String,
    },
    /// A lease proof is not valid.
    #[error("invalid lease proof {origin}: {message}")]
    InvalidProof {
        /// File path or description of where the proof came from.
        origin: String,
        /// What was wrong, without echoing the proof.
        message: String,
    },
}

impl ClientError {
    /// Stable error code, which also determines the CLI exit code.
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::Api(error) => error.code,
            Self::Connect { .. } | Self::AutoStart(_) | Self::ProtocolVersion { .. } => {
                ErrorCode::Unavailable
            }
            Self::ResponseTimeout(_) => ErrorCode::Timeout,
            Self::Transport(_) | Self::ReadFile { .. } => ErrorCode::Io,
            Self::ResponseTooLarge(_) | Self::InvalidResponse(_) | Self::Encode(_) => {
                ErrorCode::Internal
            }
            Self::InvalidConfig { .. } | Self::InvalidProof { .. } => ErrorCode::InvalidInput,
        }
    }

    /// The structured error sent by the daemon, if this is one.
    #[must_use]
    pub const fn api_error(&self) -> Option<&ApiError> {
        match self {
            Self::Api(error) => Some(error),
            _ => None,
        }
    }

    /// Convert into the wire error shape, preserving daemon-supplied details.
    #[must_use]
    pub fn to_api_error(&self) -> ApiError {
        self.api_error().map_or_else(
            || ApiError::new(self.code(), self.to_string()),
            Clone::clone,
        )
    }
}

/// Blocking client for the local Slateyard daemon. Each request uses its own connection.
#[derive(Debug, Clone)]
pub struct SlateyardClient {
    socket_path: PathBuf,
    auto_start: bool,
    timeout: Option<Duration>,
    actor: Option<String>,
    request_id: Option<RequestId>,
    daemon_program: Option<PathBuf>,
}

impl SlateyardClient {
    /// Create a client that never starts the daemon.
    #[must_use]
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self::with_auto_start(socket_path, false)
    }

    /// Create a client that optionally starts the daemon when nothing is listening.
    #[must_use]
    pub fn with_auto_start(socket_path: impl Into<PathBuf>, auto_start: bool) -> Self {
        Self {
            socket_path: socket_path.into(),
            auto_start,
            timeout: None,
            actor: None,
            request_id: None,
            daemon_program: None,
        }
    }

    /// Override how long to wait for a reply. For [`Self::wait_event`] this is the grace period
    /// added on top of the requested wait.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Set the actor label sent with every request.
    #[must_use]
    pub fn with_actor(mut self, actor: Option<String>) -> Self {
        self.actor = actor;
        self
    }

    /// Set the idempotency key sent with mutating requests. Reads never carry it, so lookups made
    /// before a mutation cannot consume the key.
    #[must_use]
    pub fn with_request_id(mut self, request_id: Option<RequestId>) -> Self {
        self.request_id = request_id;
        self
    }

    /// Override the daemon executable used by auto-start.
    #[must_use]
    pub fn with_daemon_program(mut self, program: impl Into<PathBuf>) -> Self {
        self.daemon_program = Some(program.into());
        self
    }

    /// Socket path this client connects to.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Send one request and return the matching response variant.
    ///
    /// # Errors
    /// Returns [`ClientError::Api`] when the daemon rejects the request, and other variants for
    /// connection, framing, or protocol failures.
    pub fn call(&self, request: Request) -> Result<Response, ClientError> {
        self.send(request, self.actor.clone())
    }

    fn send(&self, request: Request, actor: Option<String>) -> Result<Response, ClientError> {
        let expected = expected_kind(&request);
        let limit = self.reply_limit(&request);
        let request_id = if is_mutation(&request) {
            self.request_id.clone()
        } else {
            None
        };
        let envelope = RequestEnvelope::new(request, actor, request_id);
        let mut line = serde_json::to_vec(&envelope).map_err(ClientError::Encode)?;
        line.push(b'\n');

        let mut stream = self.connect()?;
        let deadline = Instant::now().checked_add(limit);
        stream
            .set_write_timeout(Some(limit.max(Duration::from_millis(1))))
            .map_err(ClientError::Transport)?;
        stream
            .write_all(&line)
            .map_err(|error| transport_error(error, limit))?;
        let frame = read_frame(&mut stream, deadline, limit)?;
        let response = decode(&frame)?;
        let found = response_kind(&response);
        if found == expected {
            Ok(response)
        } else {
            Err(unexpected(expected, &response))
        }
    }

    fn reply_limit(&self, request: &Request) -> Duration {
        match request {
            Request::WaitEvent { timeout_ms, .. } => Duration::from_millis(*timeout_ms)
                .saturating_add(self.timeout.unwrap_or(DEFAULT_TIMEOUT)),
            Request::ClaimThread { .. } | Request::Backup { .. } => {
                self.timeout.unwrap_or(SLOW_TIMEOUT)
            }
            Request::ExecLatchrun { .. } => self.timeout.unwrap_or(LATCHRUN_EXEC_TIMEOUT),
            _ => self.timeout.unwrap_or(DEFAULT_TIMEOUT),
        }
    }

    fn connect(&self) -> Result<UnixStream, ClientError> {
        match UnixStream::connect(&self.socket_path) {
            Ok(stream) => Ok(stream),
            Err(error)
                if self.auto_start
                    && matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
            {
                self.start_daemon()
            }
            Err(source) => Err(ClientError::Connect {
                path: self.socket_path.clone(),
                source,
            }),
        }
    }

    /// Spawn the daemon in its own process group and wait until the socket accepts connections.
    fn start_daemon(&self) -> Result<UnixStream, ClientError> {
        let socket = std::path::absolute(&self.socket_path)
            .map_err(|error| ClientError::AutoStart(format!("invalid socket path: {error}")))?;
        let program = self.daemon_program.clone().unwrap_or_else(locate_daemon);
        let mut child = Command::new(&program)
            .arg("--socket")
            .arg(&socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .current_dir("/")
            .process_group(0)
            .spawn()
            .map_err(|error| {
                ClientError::AutoStart(format!("cannot run {}: {error}", program.display()))
            })?;

        let deadline = Instant::now().checked_add(STARTUP_TIMEOUT);
        // An early exit is not fatal by itself: another client may have won the start race.
        let mut exit = None;
        loop {
            let last_error = match UnixStream::connect(&socket) {
                Ok(stream) => {
                    reap(child);
                    return Ok(stream);
                }
                Err(error) => error,
            };
            if exit.is_none() {
                exit = child.try_wait().ok().flatten();
            }
            if deadline.is_none_or(|deadline| Instant::now() >= deadline) {
                let state = exit.map_or_else(
                    || "is still running".to_owned(),
                    |status| format!("exited with {status}"),
                );
                reap(child);
                return Err(ClientError::AutoStart(format!(
                    "{} {state} but {} did not accept connections within {STARTUP_TIMEOUT:?} \
                     ({last_error}); run `{DAEMON_BINARY} --socket {}` to see why",
                    program.display(),
                    socket.display(),
                    socket.display()
                )));
            }
            thread::sleep(STARTUP_POLL);
        }
    }

    /// Check daemon health and instance identity.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn ping(&self) -> Result<Pong, ClientError> {
        match self.call(Request::Ping)? {
            Response::Pong {
                instance_id,
                cursor,
            } => Ok(Pong {
                instance_id,
                cursor,
            }),
            other => Err(unexpected("pong", &other)),
        }
    }

    /// Create or ensure a board exists.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn init_board(&self, params: InitBoardParams) -> Result<BoardInit, ClientError> {
        let request = Request::InitBoard {
            name: params.name,
            repo_root: params.repo_root,
            git_common_dir: params.git_common_dir,
            default_channel: params.default_channel,
        };
        match self.call(request)? {
            Response::Board {
                board,
                default_channel,
            } => Ok(BoardInit {
                board,
                default_channel,
            }),
            other => Err(unexpected("board", &other)),
        }
    }

    /// List all boards.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn list_boards(&self) -> Result<Vec<Board>, ClientError> {
        match self.call(Request::ListBoards)? {
            Response::Boards { boards } => Ok(boards),
            other => Err(unexpected("boards", &other)),
        }
    }

    /// Add a channel to a board.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn create_channel(
        &self,
        board: &str,
        name: &str,
        default_schema_id: Option<SchemaId>,
    ) -> Result<Channel, ClientError> {
        let request = Request::CreateChannel {
            board: board.to_owned(),
            name: name.to_owned(),
            default_schema_id,
        };
        match self.call(request)? {
            Response::Channel { channel } => Ok(channel),
            other => Err(unexpected("channel", &other)),
        }
    }

    /// List the channels of a board.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn list_channels(&self, board: &str) -> Result<Vec<Channel>, ClientError> {
        let request = Request::ListChannels {
            board: board.to_owned(),
        };
        match self.call(request)? {
            Response::Channels { channels } => Ok(channels),
            other => Err(unexpected("channels", &other)),
        }
    }

    /// Register a custom JSON Schema revision for a card type.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn add_schema(
        &self,
        board: &str,
        card_type: &str,
        schema: serde_json::Value,
    ) -> Result<CardSchema, ClientError> {
        let request = Request::AddSchema {
            board: board.to_owned(),
            card_type: card_type.to_owned(),
            schema,
        };
        match self.call(request)? {
            Response::Schema { schema } => Ok(schema),
            other => Err(unexpected("schema", &other)),
        }
    }

    /// List built-in and board schemas.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn list_schemas(&self, board: &str) -> Result<Vec<CardSchema>, ClientError> {
        let request = Request::ListSchemas {
            board: board.to_owned(),
        };
        match self.call(request)? {
            Response::Schemas { schemas } => Ok(schemas),
            other => Err(unexpected("schemas", &other)),
        }
    }

    /// Open a new thread.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn create_thread(
        &self,
        board: &str,
        channel: &str,
        title: &str,
        labels: Vec<String>,
    ) -> Result<Thread, ClientError> {
        self.create_thread_with(CreateThreadParams {
            board: board.to_owned(),
            channel: channel.to_owned(),
            title: title.to_owned(),
            labels,
            external_key: None,
        })
        .map(|created| created.thread)
    }

    /// Open a new thread, or with an external key, return the open thread that already
    /// carries it.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn create_thread_with(
        &self,
        params: CreateThreadParams,
    ) -> Result<ThreadCreated, ClientError> {
        let request = Request::CreateThread {
            board: params.board,
            channel: params.channel,
            title: params.title,
            labels: params.labels,
            external_key: params.external_key,
        };
        match self.call(request)? {
            Response::Thread { thread, created } => Ok(ThreadCreated {
                thread,
                // A daemon that predates external keys always opened a new thread.
                created: created.unwrap_or(true),
            }),
            other => Err(unexpected("thread", &other)),
        }
    }

    /// List threads with optional filters.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn list_threads(
        &self,
        board: &str,
        filter: ThreadFilter,
    ) -> Result<ThreadList, ClientError> {
        let request = Request::ListThreads {
            board: board.to_owned(),
            channel: filter.channel,
            state: filter.state,
            label: filter.label,
            external_key: filter.external_key,
        };
        match self.call(request)? {
            Response::Threads { threads, cursor } => Ok(ThreadList { threads, cursor }),
            other => Err(unexpected("threads", &other)),
        }
    }

    /// Fetch a thread with its cards and attempts.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn get_thread(
        &self,
        board: &str,
        thread: ThreadNumber,
    ) -> Result<ThreadDetail, ClientError> {
        let request = Request::GetThread {
            board: board.to_owned(),
            thread,
        };
        match self.call(request)? {
            Response::ThreadDetail {
                thread,
                cards,
                attempts,
                cursor,
            } => Ok(ThreadDetail {
                thread,
                cards,
                attempts,
                cursor,
            }),
            other => Err(unexpected("thread_detail", &other)),
        }
    }

    /// Run every publish check on a Lua source without publishing it; with `format`, format
    /// it with `StyLua` first and return the formatted source.
    ///
    /// # Errors
    /// See [`Self::call`]; format and lint failures carry `lint_failed` diagnostics.
    pub fn check_script(
        &self,
        name: &str,
        source: &str,
        format: bool,
    ) -> Result<ScriptCheck, ClientError> {
        let request = Request::CheckScript {
            name: name.to_owned(),
            source: source.to_owned(),
            format,
        };
        match self.call(request)? {
            Response::ScriptChecked {
                name,
                digest,
                dependencies,
                formatted,
            } => Ok(ScriptCheck {
                name,
                digest,
                dependencies,
                formatted,
            }),
            other => Err(unexpected("script_checked", &other)),
        }
    }

    /// Validate and publish the next revision of a Lua package: a workspace package with
    /// `board: None`, or a project-local one (addressed as `local:<name>`). With `format`,
    /// the source is formatted with `StyLua` before the checks.
    ///
    /// # Errors
    /// See [`Self::call`]; format and lint failures carry `lint_failed` diagnostics.
    pub fn publish_script(
        &self,
        board: Option<&str>,
        name: &str,
        kind: ScriptKind,
        source: &str,
        format: bool,
    ) -> Result<ScriptRevision, ClientError> {
        let request = Request::PublishScript {
            board: board.map(str::to_owned),
            name: name.to_owned(),
            kind,
            source: source.to_owned(),
            format,
        };
        match self.call(request)? {
            Response::ScriptPublished { revision, .. } => Ok(revision),
            other => Err(unexpected("script_published", &other)),
        }
    }

    /// List the packages a project can use (workspace packages and its own), or every
    /// package with `board: None`.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn list_scripts(&self, board: Option<&str>) -> Result<Vec<ScriptPackage>, ClientError> {
        let request = Request::ListScripts {
            board: board.map(str::to_owned),
        };
        match self.call(request)? {
            Response::Scripts { scripts } => Ok(scripts),
            other => Err(unexpected("scripts", &other)),
        }
    }

    /// Fetch one package revision (the latest when `revision` is `None`).
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn get_script(
        &self,
        board: Option<&str>,
        name: &str,
        revision: Option<u32>,
    ) -> Result<ScriptDetail, ClientError> {
        let request = Request::GetScript {
            board: board.map(str::to_owned),
            name: name.to_owned(),
            revision,
        };
        match self.call(request)? {
            Response::ScriptDetail { package, revision } => Ok(ScriptDetail { package, revision }),
            other => Err(unexpected("script_detail", &other)),
        }
    }

    /// Run a runnable package and commit its plan atomically, or with `dry_run` only return
    /// the plan it proposes, writing nothing.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn run_script(&self, params: RunScriptParams) -> Result<ScriptRun, ClientError> {
        let request = Request::RunScript {
            board: params.board,
            name: params.name,
            revision: params.revision,
            args: params.args,
            proof: params.proof,
            dry_run: params.dry_run,
        };
        match self.call(request)? {
            Response::ScriptRan {
                name,
                revision,
                plan,
                cards_posted,
                mutations_applied,
                dry_run,
            } => Ok(ScriptRun {
                name,
                revision,
                plan,
                cards_posted,
                mutations_applied,
                dry_run,
            }),
            other => Err(unexpected("script_ran", &other)),
        }
    }

    /// Register a hook pinned to a runnable revision.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn add_hook(&self, params: AddHookParams) -> Result<Hook, ClientError> {
        let request = Request::AddHook {
            board: params.board,
            name: params.name,
            script_name: params.script_name,
            script_revision: params.script_revision,
            event_kind: params.event_kind,
            channel_filter: params.channel_filter,
            board_filter: params.board_filter,
            card_type_filter: params.card_type_filter,
            label_filter: params.label_filter,
        };
        match self.call(request)? {
            Response::Hook { hook } => Ok(hook),
            other => Err(unexpected("hook", &other)),
        }
    }

    /// List the hooks that apply to a project (its own and matching workspace hooks), or
    /// every hook with `board: None`, with their most recent runs.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn list_hooks(&self, board: Option<&str>) -> Result<HookList, ClientError> {
        let request = Request::ListHooks {
            board: board.map(str::to_owned),
        };
        match self.call(request)? {
            Response::Hooks { hooks, recent_runs } => Ok(HookList { hooks, recent_runs }),
            other => Err(unexpected("hooks", &other)),
        }
    }

    /// Remove a hook so it no longer runs; returns its name.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn remove_hook(&self, board: Option<&str>, name: &str) -> Result<String, ClientError> {
        let request = Request::RemoveHook {
            board: board.map(str::to_owned),
            name: name.to_owned(),
        };
        match self.call(request)? {
            Response::HookRemoved { name } => Ok(name),
            other => Err(unexpected("hook_removed", &other)),
        }
    }

    /// Enable or disable a hook (`board: None` for a workspace hook). Enabling a hook that
    /// waits for approval approves it and needs an operator.
    ///
    /// # Errors
    /// See [`Self::call`]; a non-operator approval fails with `permission_denied`.
    pub fn set_hook_enabled(
        &self,
        board: Option<&str>,
        name: &str,
        enabled: bool,
    ) -> Result<Hook, ClientError> {
        let request = Request::SetHookEnabled {
            board: board.map(str::to_owned),
            name: name.to_owned(),
            enabled,
        };
        match self.call(request)? {
            Response::Hook { hook } => Ok(hook),
            other => Err(unexpected("hook", &other)),
        }
    }

    /// Approve an alias for one exact command in one Latchrun session.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn add_latchrun_alias(
        &self,
        params: AddLatchrunAliasParams,
    ) -> Result<LatchrunAliasRecord, ClientError> {
        let request = Request::AddLatchrunAlias {
            board: params.board,
            name: params.name,
            session: params.session,
            argv: params.argv,
            worktree_root_prefix: params.worktree_root_prefix,
        };
        match self.call(request)? {
            Response::LatchrunAlias { alias } => Ok(alias),
            other => Err(unexpected("latchrun_alias", &other)),
        }
    }

    /// List a board's Latchrun aliases.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn list_latchrun_aliases(
        &self,
        board: &str,
    ) -> Result<Vec<LatchrunAliasRecord>, ClientError> {
        let request = Request::ListLatchrunAliases {
            board: board.to_owned(),
        };
        match self.call(request)? {
            Response::LatchrunAliases { aliases } => Ok(aliases),
            other => Err(unexpected("latchrun_aliases", &other)),
        }
    }

    /// Remove a Latchrun alias; returns its name.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn remove_latchrun_alias(&self, board: &str, name: &str) -> Result<String, ClientError> {
        let request = Request::RemoveLatchrunAlias {
            board: board.to_owned(),
            name: name.to_owned(),
        };
        match self.call(request)? {
            Response::LatchrunAliasRemoved { name } => Ok(name),
            other => Err(unexpected("latchrun_alias_removed", &other)),
        }
    }

    /// Sessions of the local Latchrun service.
    ///
    /// # Errors
    /// Returns [`ErrorCode::Unavailable`] when Latchrun is not running. See also
    /// [`Self::call`].
    pub fn list_latchrun_sessions(&self) -> Result<Vec<LatchrunSessionInfo>, ClientError> {
        match self.call(Request::ListLatchrunSessions)? {
            Response::LatchrunSessions { sessions } => Ok(sessions),
            other => Err(unexpected("latchrun_sessions", &other)),
        }
    }

    /// Run an alias through Latchrun as the holder of a live lease. Only the status comes
    /// back, never the command's output.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn exec_latchrun(&self, params: ExecLatchrunParams) -> Result<LatchrunExec, ClientError> {
        let request = Request::ExecLatchrun {
            board: params.board,
            thread: params.thread,
            alias: params.alias,
            proof: params.proof,
        };
        match self.call(request)? {
            Response::LatchrunExecuted {
                alias,
                operation_id,
                outcome,
                policy_denied_card,
            } => Ok(LatchrunExec {
                alias,
                operation_id,
                outcome,
                policy_denied_card,
            }),
            other => Err(unexpected("latchrun_executed", &other)),
        }
    }

    /// Post a typed card.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn post_card(&self, params: PostCardParams) -> Result<CardPosted, ClientError> {
        let request = Request::PostCard {
            board: params.board,
            thread: params.thread,
            card_type: params.card_type,
            data: params.data,
            proof: params.proof,
        };
        match self.call(request)? {
            Response::CardPosted {
                card,
                renewed,
                remaining_ms,
            } => Ok(CardPosted {
                card,
                renewed,
                remaining_ms,
            }),
            other => Err(unexpected("card_posted", &other)),
        }
    }

    /// Add (`add == true`) or remove a label.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn label_thread(
        &self,
        board: &str,
        thread: ThreadNumber,
        label: &str,
        add: bool,
    ) -> Result<Thread, ClientError> {
        let request = Request::LabelThread {
            board: board.to_owned(),
            thread,
            label: label.to_owned(),
            add,
        };
        match self.call(request)? {
            Response::Thread { thread, .. } => Ok(thread),
            other => Err(unexpected("thread", &other)),
        }
    }

    /// Close an open thread as cancelled, with an optional reason.
    ///
    /// # Errors
    /// See [`Self::call`]. A thread with a live lease fails with `lease_held`.
    pub fn cancel_thread(
        &self,
        board: &str,
        thread: ThreadNumber,
        reason: Option<&str>,
    ) -> Result<Thread, ClientError> {
        let request = Request::CancelThread {
            board: board.to_owned(),
            thread,
            reason: reason.map(ToOwned::to_owned),
        };
        match self.call(request)? {
            Response::Thread { thread, .. } => Ok(thread),
            other => Err(unexpected("thread", &other)),
        }
    }

    /// Open a done or cancelled thread again.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn reopen_thread(&self, board: &str, thread: ThreadNumber) -> Result<Thread, ClientError> {
        let request = Request::ReopenThread {
            board: board.to_owned(),
            thread,
        };
        match self.call(request)? {
            Response::Thread { thread, .. } => Ok(thread),
            other => Err(unexpected("thread", &other)),
        }
    }

    /// Claim a thread. The actor in `params` is also used as the envelope actor.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn claim_thread(&self, params: ClaimParams) -> Result<Claimed, ClientError> {
        let actor = params.actor.clone();
        let request = Request::ClaimThread {
            board: params.board,
            thread: params.thread,
            channel: params.channel,
            label: params.label,
            actor: params.actor,
            ttl_secs: params.ttl_secs,
            worktree: params.worktree,
            runner: params.runner,
            command: params.command,
            runner_options: params.runner_options,
            base_commit: params.base_commit,
            from_attempt: params.from_attempt,
            resume: params.resume,
        };
        match self.send(request, Some(actor))? {
            Response::Claimed {
                thread,
                actor,
                proof,
                remaining_ms,
                expires_at_ms,
                worktree,
                session,
            } => Ok(Claimed {
                thread,
                actor,
                proof,
                remaining_ms,
                expires_at_ms,
                worktree,
                session,
            }),
            other => Err(unexpected("claimed", &other)),
        }
    }

    /// Renew an active lease.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn renew_lease(
        &self,
        board: &str,
        thread: ThreadNumber,
        proof: LeaseProof,
        ttl_secs: Option<u64>,
    ) -> Result<Renewed, ClientError> {
        let request = Request::RenewLease {
            board: board.to_owned(),
            thread,
            proof,
            ttl_secs,
        };
        match self.call(request)? {
            Response::Renewed {
                thread,
                remaining_ms,
                expires_at_ms,
            } => Ok(Renewed {
                thread,
                remaining_ms,
                expires_at_ms,
            }),
            other => Err(unexpected("renewed", &other)),
        }
    }

    /// Release a lease, optionally completing the thread.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn release_lease(
        &self,
        board: &str,
        thread: ThreadNumber,
        proof: LeaseProof,
        done: bool,
        keep_session: bool,
    ) -> Result<Released, ClientError> {
        let request = Request::ReleaseLease {
            board: board.to_owned(),
            thread,
            proof,
            done,
            keep_session,
        };
        match self.call(request)? {
            Response::Released { thread, state } => Ok(Released { thread, state }),
            other => Err(unexpected("released", &other)),
        }
    }

    /// Active leases and attention items for one board, or all boards with `None`.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn status(&self, board: Option<&str>) -> Result<StatusSnapshot, ClientError> {
        let request = Request::Status {
            board: board.map(str::to_owned),
        };
        match self.call(request)? {
            Response::Status {
                cursor,
                active,
                attention,
                latchrun_sessions,
            } => Ok(StatusSnapshot {
                cursor,
                active,
                attention,
                latchrun_sessions,
            }),
            other => Err(unexpected("status", &other)),
        }
    }

    /// Command needed to attach to a thread's runner session.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn attach_info(
        &self,
        board: &str,
        thread: ThreadNumber,
    ) -> Result<AttachInfo, ClientError> {
        let request = Request::AttachInfo {
            board: board.to_owned(),
            thread,
        };
        match self.call(request)? {
            Response::Attach { thread, attach } => Ok(AttachInfo { thread, attach }),
            other => Err(unexpected("attach", &other)),
        }
    }

    /// Queue a message for the agent in a thread's active runner session (T3 Code only).
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidInput`] for runners that cannot be steered and
    /// [`ErrorCode::NotFound`] when the thread has no active session. See also [`Self::call`].
    pub fn send_session_message(
        &self,
        board: &str,
        thread: ThreadNumber,
        message: &str,
    ) -> Result<SessionMessageSent, ClientError> {
        let request = Request::SendSessionMessage {
            board: board.to_owned(),
            thread,
            message: message.to_owned(),
        };
        match self.call(request)? {
            Response::SessionMessageSent { thread, session_id } => {
                Ok(SessionMessageSent { thread, session_id })
            }
            other => Err(unexpected("session_message_sent", &other)),
        }
    }

    /// Block until a matching event arrives or the wait times out.
    ///
    /// # Errors
    /// Returns [`ClientError::Api`] with [`ErrorCode::Timeout`] when nothing matched in time.
    /// See also [`Self::call`].
    pub fn wait_event(&self, params: WaitParams) -> Result<BoardEvent, ClientError> {
        let request = Request::WaitEvent {
            board: params.board,
            channel: params.channel,
            kinds: params.kinds,
            since: params.since,
            timeout_ms: params.timeout_ms,
        };
        match self.call(request)? {
            Response::Event { event } => Ok(event),
            other => Err(unexpected("event", &other)),
        }
    }

    /// Run daemon health checks.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn doctor(&self) -> Result<Vec<DoctorCheck>, ClientError> {
        match self.call(Request::Doctor)? {
            Response::Doctor { checks } => Ok(checks),
            other => Err(unexpected("doctor", &other)),
        }
    }

    /// Write a database backup. `destination` is interpreted by the daemon, so pass an absolute
    /// path.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn backup(&self, destination: &str) -> Result<String, ClientError> {
        let request = Request::Backup {
            destination: destination.to_owned(),
        };
        match self.call(request)? {
            Response::BackupComplete { destination } => Ok(destination),
            other => Err(unexpected("backup_complete", &other)),
        }
    }

    /// Threads across every board (or only `boards`, when not empty), most recently updated
    /// first. The state and board filters apply before `limit`; the list's `total` counts
    /// every match.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn list_fleet_threads(
        &self,
        state: Option<ThreadState>,
        boards: Vec<String>,
        limit: Option<u32>,
    ) -> Result<FleetThreadList, ClientError> {
        match self.call(Request::ListFleetThreads {
            state,
            boards,
            limit,
        })? {
            Response::FleetThreads {
                threads,
                total,
                cursor,
            } => Ok(FleetThreadList {
                threads,
                total,
                cursor,
            }),
            other => Err(unexpected("fleet_threads", &other)),
        }
    }

    /// Workspace statistics of `boards` (the whole workspace when empty), with `days` of
    /// daily activity (default 14, clamped to `1..=90` by the daemon).
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn workspace_stats(
        &self,
        boards: &[String],
        days: Option<u32>,
    ) -> Result<WorkspaceStats, ClientError> {
        match self.call(Request::WorkspaceStats {
            boards: boards.to_vec(),
            days,
        })? {
            Response::WorkspaceStats { stats } => Ok(stats),
            other => Err(unexpected("workspace_stats", &other)),
        }
    }

    /// Recent events across the fleet: the newest page without `since`, or the events after
    /// `since` (oldest first) for polling.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn list_events(&self, params: ListEventsParams) -> Result<FleetEventList, ClientError> {
        let request = Request::ListEvents {
            board: params.board,
            channel: params.channel,
            kinds: params.kinds,
            exclude_kinds: params.exclude_kinds,
            since: params.since,
            limit: params.limit,
        };
        match self.call(request)? {
            Response::Events { events, cursor } => Ok(FleetEventList { events, cursor }),
            other => Err(unexpected("events", &other)),
        }
    }

    /// Approve a schedule.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn add_schedule(&self, params: AddScheduleParams) -> Result<Schedule, ClientError> {
        let request = Request::AddSchedule {
            board: params.board,
            name: params.name,
            every_secs: params.every_secs,
            cron: params.cron,
            timezone: params.timezone,
            script_name: params.script_name,
            script_revision: params.script_revision,
            mode: params.mode,
        };
        match self.call(request)? {
            Response::Schedule { schedule } => Ok(schedule),
            other => Err(unexpected("schedule", &other)),
        }
    }

    /// List schedules and their recent runs: a board's (or, with `board: None`, the
    /// fleet-wide ones), or every schedule when `all` is set.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn list_schedules(
        &self,
        board: Option<&str>,
        all: bool,
    ) -> Result<ScheduleList, ClientError> {
        let request = Request::ListSchedules {
            board: board.map(str::to_owned),
            all,
        };
        match self.call(request)? {
            Response::Schedules {
                schedules,
                recent_runs,
            } => Ok(ScheduleList {
                schedules,
                recent_runs,
            }),
            other => Err(unexpected("schedules", &other)),
        }
    }

    /// Pause (`enabled: false`) or resume a schedule.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn set_schedule_enabled(
        &self,
        board: Option<&str>,
        name: &str,
        enabled: bool,
    ) -> Result<Schedule, ClientError> {
        let request = Request::SetScheduleEnabled {
            board: board.map(str::to_owned),
            name: name.to_owned(),
            enabled,
        };
        match self.call(request)? {
            Response::Schedule { schedule } => Ok(schedule),
            other => Err(unexpected("schedule", &other)),
        }
    }

    /// Remove a schedule.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn remove_schedule(
        &self,
        board: Option<&str>,
        name: &str,
    ) -> Result<Schedule, ClientError> {
        let request = Request::RemoveSchedule {
            board: board.map(str::to_owned),
            name: name.to_owned(),
        };
        match self.call(request)? {
            Response::Schedule { schedule } => Ok(schedule),
            other => Err(unexpected("schedule", &other)),
        }
    }

    /// Ask the daemon to shut down.
    ///
    /// # Errors
    /// See [`Self::call`].
    pub fn shutdown(&self) -> Result<(), ClientError> {
        match self.call(Request::Shutdown)? {
            Response::ShuttingDown => Ok(()),
            other => Err(unexpected("shutting_down", &other)),
        }
    }
}

/// Prefer the daemon installed next to the current executable, then fall back to `PATH`.
fn locate_daemon() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(DAEMON_BINARY)))
        .filter(|candidate| candidate.is_file())
        .unwrap_or_else(|| PathBuf::from(DAEMON_BINARY))
}

/// Collect the child's exit status in the background so long-lived clients leave no zombie.
fn reap(mut child: Child) {
    thread::spawn(move || {
        // Nothing useful can be done if waiting on a detached daemon fails.
        let _ = child.wait();
    });
}

fn transport_error(error: io::Error, limit: Duration) -> ClientError {
    if matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ) {
        ClientError::ResponseTimeout(limit)
    } else {
        ClientError::Transport(error)
    }
}

/// Read one newline-terminated frame, bounded in size and by an overall deadline.
fn read_frame(
    stream: &mut UnixStream,
    deadline: Option<Instant>,
    limit: Duration,
) -> Result<Vec<u8>, ClientError> {
    let mut frame = Vec::new();
    let mut chunk = vec![0_u8; READ_CHUNK];
    loop {
        if let Some(deadline) = deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ClientError::ResponseTimeout(limit));
            }
            match stream.set_read_timeout(Some(remaining)) {
                Ok(()) => {}
                // Some platforms reject socket options once the peer has closed; the read below
                // then returns immediately.
                Err(error) if error.kind() == io::ErrorKind::InvalidInput => {}
                Err(error) => return Err(ClientError::Transport(error)),
            }
        }
        let count = match stream.read(&mut chunk) {
            Ok(0) => {
                return Err(ClientError::InvalidResponse(
                    "the connection closed before a complete response line".to_owned(),
                ));
            }
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(transport_error(error, limit)),
        };
        let received = chunk.get(..count).unwrap_or(&chunk);
        let newline = received.iter().position(|byte| *byte == b'\n');
        let part = newline
            .and_then(|end| received.get(..end))
            .unwrap_or(received);
        if frame.len().saturating_add(part.len()) > MAX_RESPONSE_BYTES {
            return Err(ClientError::ResponseTooLarge(MAX_RESPONSE_BYTES));
        }
        frame.extend_from_slice(part);
        if newline.is_some() {
            return Ok(frame);
        }
    }
}

/// Check the protocol version before interpreting the rest, so a newer daemon produces a version
/// error instead of a confusing parse error.
fn decode(frame: &[u8]) -> Result<Response, ClientError> {
    let invalid = |error: serde_json::Error| ClientError::InvalidResponse(error.to_string());
    let value: serde_json::Value = serde_json::from_slice(frame).map_err(invalid)?;
    let found = value
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| ClientError::InvalidResponse("missing protocol version".to_owned()))?;
    if found != u64::from(PROTOCOL_VERSION) {
        return Err(ClientError::ProtocolVersion {
            expected: PROTOCOL_VERSION,
            found,
        });
    }
    let envelope: ResponseEnvelope = serde_json::from_value(value).map_err(invalid)?;
    envelope.result.map_err(ClientError::Api)
}

fn unexpected(expected: &str, response: &Response) -> ClientError {
    ClientError::InvalidResponse(format!(
        "expected a `{expected}` response, got `{}`",
        response_kind(response)
    ))
}

const fn is_mutation(request: &Request) -> bool {
    match request {
        Request::InitBoard { .. }
        | Request::CreateChannel { .. }
        | Request::AddSchema { .. }
        | Request::CreateThread { .. }
        | Request::PostCard { .. }
        | Request::LabelThread { .. }
        | Request::CancelThread { .. }
        | Request::ReopenThread { .. }
        | Request::ClaimThread { .. }
        | Request::RenewLease { .. }
        | Request::ReleaseLease { .. }
        | Request::Backup { .. }
        | Request::PublishScript { .. }
        | Request::RunScript { .. }
        | Request::AddHook { .. }
        | Request::SetHookEnabled { .. }
        | Request::RemoveHook { .. }
        | Request::AddLatchrunAlias { .. }
        | Request::RemoveLatchrunAlias { .. }
        | Request::ExecLatchrun { .. }
        | Request::SendSessionMessage { .. }
        | Request::AddSchedule { .. }
        | Request::SetScheduleEnabled { .. }
        | Request::RemoveSchedule { .. }
        | Request::Shutdown => true,
        Request::Ping
        | Request::ListBoards
        | Request::ListChannels { .. }
        | Request::ListSchemas { .. }
        | Request::ListThreads { .. }
        | Request::GetThread { .. }
        | Request::Status { .. }
        | Request::AttachInfo { .. }
        | Request::WaitEvent { .. }
        | Request::CheckScript { .. }
        | Request::ListScripts { .. }
        | Request::GetScript { .. }
        | Request::ListHooks { .. }
        | Request::ListLatchrunAliases { .. }
        | Request::ListLatchrunSessions
        | Request::ListSchedules { .. }
        | Request::ListFleetThreads { .. }
        | Request::ListEvents { .. }
        | Request::WorkspaceStats { .. }
        | Request::Doctor => false,
    }
}

const fn expected_kind(request: &Request) -> &'static str {
    match request {
        Request::Ping => "pong",
        Request::InitBoard { .. } => "board",
        Request::ListBoards => "boards",
        Request::CreateChannel { .. } => "channel",
        Request::ListChannels { .. } => "channels",
        Request::AddSchema { .. } => "schema",
        Request::ListSchemas { .. } => "schemas",
        Request::CreateThread { .. }
        | Request::LabelThread { .. }
        | Request::CancelThread { .. }
        | Request::ReopenThread { .. } => "thread",
        Request::ListThreads { .. } => "threads",
        Request::GetThread { .. } => "thread_detail",
        Request::PostCard { .. } => "card_posted",
        Request::ClaimThread { .. } => "claimed",
        Request::RenewLease { .. } => "renewed",
        Request::ReleaseLease { .. } => "released",
        Request::Status { .. } => "status",
        Request::AttachInfo { .. } => "attach",
        Request::SendSessionMessage { .. } => "session_message_sent",
        Request::WaitEvent { .. } => "event",
        Request::Doctor => "doctor",
        Request::Backup { .. } => "backup_complete",
        Request::Shutdown => "shutting_down",
        Request::CheckScript { .. } => "script_checked",
        Request::PublishScript { .. } => "script_published",
        Request::ListScripts { .. } => "scripts",
        Request::GetScript { .. } => "script_detail",
        Request::RunScript { .. } => "script_ran",
        Request::AddHook { .. } | Request::SetHookEnabled { .. } => "hook",
        Request::ListHooks { .. } => "hooks",
        Request::RemoveHook { .. } => "hook_removed",
        Request::AddLatchrunAlias { .. } => "latchrun_alias",
        Request::ListLatchrunAliases { .. } => "latchrun_aliases",
        Request::RemoveLatchrunAlias { .. } => "latchrun_alias_removed",
        Request::ListLatchrunSessions => "latchrun_sessions",
        Request::ExecLatchrun { .. } => "latchrun_executed",
        Request::AddSchedule { .. }
        | Request::SetScheduleEnabled { .. }
        | Request::RemoveSchedule { .. } => "schedule",
        Request::ListSchedules { .. } => "schedules",
        Request::ListFleetThreads { .. } => "fleet_threads",
        Request::ListEvents { .. } => "events",
        Request::WorkspaceStats { .. } => "workspace_stats",
    }
}

const fn response_kind(response: &Response) -> &'static str {
    match response {
        Response::Pong { .. } => "pong",
        Response::Board { .. } => "board",
        Response::Boards { .. } => "boards",
        Response::Channel { .. } => "channel",
        Response::Channels { .. } => "channels",
        Response::Schema { .. } => "schema",
        Response::Schemas { .. } => "schemas",
        Response::Thread { .. } => "thread",
        Response::Threads { .. } => "threads",
        Response::ThreadDetail { .. } => "thread_detail",
        Response::CardPosted { .. } => "card_posted",
        Response::Claimed { .. } => "claimed",
        Response::Renewed { .. } => "renewed",
        Response::Released { .. } => "released",
        Response::Status { .. } => "status",
        Response::Attach { .. } => "attach",
        Response::SessionMessageSent { .. } => "session_message_sent",
        Response::Event { .. } => "event",
        Response::Doctor { .. } => "doctor",
        Response::BackupComplete { .. } => "backup_complete",
        Response::ShuttingDown => "shutting_down",
        Response::ScriptChecked { .. } => "script_checked",
        Response::ScriptPublished { .. } => "script_published",
        Response::Scripts { .. } => "scripts",
        Response::ScriptDetail { .. } => "script_detail",
        Response::ScriptRan { .. } => "script_ran",
        Response::Hook { .. } => "hook",
        Response::Hooks { .. } => "hooks",
        Response::HookRemoved { .. } => "hook_removed",
        Response::LatchrunAlias { .. } => "latchrun_alias",
        Response::LatchrunAliases { .. } => "latchrun_aliases",
        Response::LatchrunAliasRemoved { .. } => "latchrun_alias_removed",
        Response::LatchrunSessions { .. } => "latchrun_sessions",
        Response::LatchrunExecuted { .. } => "latchrun_executed",
        Response::Schedule { .. } => "schedule",
        Response::Schedules { .. } => "schedules",
        Response::FleetThreads { .. } => "fleet_threads",
        Response::Events { .. } => "events",
        Response::WorkspaceStats { .. } => "workspace_stats",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_timeouts_map_to_the_timeout_code() {
        let limit = Duration::from_secs(1);
        for kind in [io::ErrorKind::TimedOut, io::ErrorKind::WouldBlock] {
            let error = transport_error(io::Error::from(kind), limit);
            assert!(matches!(error, ClientError::ResponseTimeout(_)), "{kind:?}");
            assert_eq!(error.code(), ErrorCode::Timeout, "{kind:?}");
            assert_eq!(error.code().exit_code(), 4);
        }
        let broken = transport_error(io::Error::from(io::ErrorKind::BrokenPipe), limit);
        assert_eq!(broken.code(), ErrorCode::Io);
    }
}
