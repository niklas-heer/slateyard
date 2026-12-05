//! Client for the real Latchrun service over its private Unix socket.

use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;
use serde_json::Value;

use crate::{
    LatchrunClient, LatchrunError, LatchrunExecOutcome, LatchrunSessionSummary, OperationStatus,
    SubmitExactRequest,
    wire::{FrameReader, Reply, Request, validate_id, validate_submission},
};

const SOCKET_NAME: &str = "service.sock";
const MAX_RUNTIME_PATH: usize = 80;

/// Resolve the runtime directory exactly as the `latchrun` CLI does:
/// `LATCHRUN_RUNTIME_DIR` if set, otherwise `/tmp/latchrun-<uid>`.
/// Latchrun does not consult `XDG_RUNTIME_DIR`.
#[must_use]
pub fn resolve_runtime_dir(configured: Option<OsString>, uid: u32) -> PathBuf {
    configured.map_or_else(
        || PathBuf::from(format!("/tmp/latchrun-{uid}")),
        PathBuf::from,
    )
}

/// The runtime directory for this process's environment and user.
#[must_use]
pub fn default_runtime_dir() -> PathBuf {
    resolve_runtime_dir(env::var_os("LATCHRUN_RUNTIME_DIR"), current_uid())
}

/// The socket inside [`default_runtime_dir`].
#[must_use]
pub fn default_socket_path() -> PathBuf {
    default_runtime_dir().join(SOCKET_NAME)
}

fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// Deadlines for socket operations. Both must be non-zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// Writing a request, and receiving a reply or a run's acceptance.
    pub request: Duration,
    /// Total wait for an accepted command to finish.
    pub run: Duration,
}

impl Default for Timeouts {
    /// Five seconds per request, as the `latchrun` CLI uses. The run deadline
    /// sits just above Latchrun's 24-hour operation limit; lower it if a
    /// blocking call must return sooner.
    fn default() -> Self {
        Self {
            request: Duration::from_secs(5),
            run: Duration::from_mins(1441),
        }
    }
}

/// Blocking client that opens one connection per call.
#[derive(Debug, Clone)]
pub struct UnixLatchrunClient {
    runtime_dir: PathBuf,
    timeouts: Timeouts,
}

impl Default for UnixLatchrunClient {
    fn default() -> Self {
        Self::new(default_runtime_dir())
    }
}

impl UnixLatchrunClient {
    /// Use the service in this runtime directory. Safety is checked per call.
    #[must_use]
    pub fn new(runtime_dir: impl Into<PathBuf>) -> Self {
        Self {
            runtime_dir: runtime_dir.into(),
            timeouts: Timeouts::default(),
        }
    }

    /// Replace the default deadlines.
    #[must_use]
    pub const fn with_timeouts(mut self, timeouts: Timeouts) -> Self {
        self.timeouts = timeouts;
        self
    }

    /// The socket this client connects to.
    #[must_use]
    pub fn socket_path(&self) -> PathBuf {
        self.runtime_dir.join(SOCKET_NAME)
    }

    /// Apply Latchrun's own checks, then connect. Unlike the CLI, a missing
    /// runtime directory is not created.
    fn connect(&self) -> Result<UnixStream, LatchrunError> {
        check_runtime_dir(&self.runtime_dir)?;
        let socket = self.socket_path();
        let metadata = fs::symlink_metadata(&socket).map_err(|_| not_running())?;
        if !metadata.file_type().is_socket()
            || metadata.uid() != current_uid()
            || metadata.mode() & 0o077 != 0
        {
            return Err(LatchrunError::UnsafeSocket);
        }
        let stream = UnixStream::connect(socket).map_err(|_| not_running())?;
        stream
            .set_write_timeout(Some(self.timeouts.request))
            .map_err(|error| LatchrunError::Io(error.kind()))?;
        Ok(stream)
    }

    /// One request with a single `ok` or `error` reply.
    fn query(&self, request: &Request<'_>) -> Result<Value, LatchrunError> {
        let frame = request.encode()?;
        let mut stream = self.connect()?;
        stream
            .write_all(&frame)
            .map_err(|error| LatchrunError::Io(error.kind()))?;
        match FrameReader::new(stream, self.timeouts.request).next_reply()? {
            Reply::Ok(data) => Ok(data),
            Reply::Error(code) if code == "service_stopping" => {
                Err(LatchrunError::ServiceUnavailable("the service is stopping"))
            }
            Reply::Error(code) => Err(LatchrunError::Service(code)),
            _ => Err(LatchrunError::Protocol("unexpected reply to a query")),
        }
    }

    /// A query about one session, mapping Latchrun's `unknown_session`.
    fn session_query(&self, request: &Request<'_>, session: &str) -> Result<Value, LatchrunError> {
        self.query(request).map_err(|error| match error {
            LatchrunError::Service(code) if code == "unknown_session" => {
                LatchrunError::UnknownSession(session.to_owned())
            }
            other => other,
        })
    }
}

const fn not_running() -> LatchrunError {
    LatchrunError::ServiceUnavailable("start it with `latchrun service start`")
}

fn check_runtime_dir(path: &Path) -> Result<(), LatchrunError> {
    if !path.is_absolute() || path.as_os_str().len() > MAX_RUNTIME_PATH {
        return Err(LatchrunError::UnsafeRuntime);
    }
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            not_running()
        } else {
            LatchrunError::UnsafeRuntime
        }
    })?;
    if !metadata.is_dir() || metadata.uid() != current_uid() || metadata.mode() & 0o777 != 0o700 {
        return Err(LatchrunError::UnsafeRuntime);
    }
    Ok(())
}

#[derive(Deserialize)]
struct PingData {
    status: String,
    version: String,
}

#[derive(Deserialize)]
struct StatusData {
    sessions: Vec<SessionView>,
}

#[derive(Deserialize)]
struct SessionView {
    id: String,
    name: String,
    status: String,
    #[serde(default)]
    operations: Vec<OperationView>,
}

#[derive(Deserialize)]
struct OperationView {
    id: String,
    status: String,
    exit_code: Option<i32>,
}

#[derive(Deserialize)]
struct InspectData {
    session: SessionView,
    unattended: bool,
    command_scope: String,
    cache_expires_at: Option<u64>,
    sandbox_enabled: Option<bool>,
}

fn parse<'de, T: Deserialize<'de>>(data: &'de Value) -> Result<T, LatchrunError> {
    T::deserialize(data).map_err(|_| LatchrunError::Protocol("unexpected metadata shape"))
}

fn summary(raw: Value) -> Result<LatchrunSessionSummary, LatchrunError> {
    let data: InspectData = parse(&raw)?;
    Ok(LatchrunSessionSummary {
        name: data.session.name,
        state: data.session.status,
        unattended: data.unattended,
        command_scope: data.command_scope,
        cache_expires_at: data.cache_expires_at.map(|at| at.to_string()),
        sandbox_state: data
            .sandbox_enabled
            .map(|enabled| if enabled { "enabled" } else { "disabled" }.to_owned()),
        raw,
    })
}

fn operation_state(operation: &OperationView) -> OperationStatus {
    let unknown = |reason: &str| OperationStatus::Unknown {
        reason: reason.to_owned(),
    };
    match (operation.status.as_str(), operation.exit_code) {
        ("reserved" | "running", _) => OperationStatus::InFlight,
        ("succeeded", exit_code) => OperationStatus::Completed {
            exit_code: exit_code.unwrap_or(0),
        },
        ("failed", Some(exit_code)) => OperationStatus::Completed { exit_code },
        ("failed", None) => unknown("Latchrun recorded a failure without an exit code"),
        _ => unknown("Latchrun does not know how the operation ended"),
    }
}

/// Interpret an error frame. Only refusals Latchrun makes before running
/// anything become definite outcomes.
fn refusal(
    request: &SubmitExactRequest,
    code: &str,
    accepted: bool,
) -> Result<LatchrunExecOutcome, LatchrunError> {
    let operation_id = request.operation_id.clone();
    Ok(match (code, accepted) {
        // The worker re-checks the allowlist after acceptance, before executing.
        ("policy_denied", _) => LatchrunExecOutcome::PolicyDenied {
            operation_id,
            reason: "policy_denied: the command does not match the session allowlist".to_owned(),
        },
        ("session_inactive" | "unknown_session", false) => LatchrunExecOutcome::InactiveSession {
            session: request.session.clone(),
            reason: format!("{code}: the session is not active"),
        },
        ("duplicate_operation", false) => LatchrunExecOutcome::DuplicateOperation { operation_id },
        ("service_stopping" | "capacity", false) => LatchrunExecOutcome::ServiceUnavailable {
            reason: format!("{code}: Latchrun is not accepting commands"),
        },
        ("invalid_id" | "invalid_request", false) => {
            return Err(LatchrunError::Service(code.to_owned()));
        }
        _ => unknown_outcome(request, &format!("Latchrun reported `{code}`")),
    })
}

fn unknown_outcome(request: &SubmitExactRequest, cause: &str) -> LatchrunExecOutcome {
    LatchrunExecOutcome::UnknownOutcome {
        operation_id: request.operation_id.clone(),
        reason: format!("{cause}; check the operation status and do not replay it"),
    }
}

/// Follow a run to its end, discarding all output.
fn drain(
    request: &SubmitExactRequest,
    mut reader: FrameReader,
    run_timeout: Duration,
) -> Result<LatchrunExecOutcome, LatchrunError> {
    let mut accepted = false;
    loop {
        let reply = match reader.next_reply() {
            Ok(reply) => reply,
            Err(error) => return Ok(unknown_outcome(request, &error.to_string())),
        };
        match reply {
            Reply::Accepted(operation) if !accepted && operation == request.operation_id => {
                accepted = true;
                reader.set_timeout(run_timeout);
            }
            Reply::Output if accepted => {}
            Reply::Finished(exit_code) if accepted && (0..=255).contains(&exit_code) => {
                return Ok(LatchrunExecOutcome::Completed {
                    operation_id: request.operation_id.clone(),
                    exit_code,
                });
            }
            Reply::Error(code) => return refusal(request, &code, accepted),
            _ => return Ok(unknown_outcome(request, "unexpected execution reply")),
        }
    }
}

impl LatchrunClient for UnixLatchrunClient {
    fn ping(&self) -> Result<String, LatchrunError> {
        let data = self.query(&Request::Ping {})?;
        let ping: PingData = parse(&data)?;
        if ping.status == "running" {
            Ok(ping.version)
        } else {
            Err(LatchrunError::ServiceUnavailable(
                "the service is not running",
            ))
        }
    }

    /// Latchrun's status reply omits grant and cache metadata, so each session
    /// is also inspected. A session pruned in between is left out.
    fn list_sessions(&self) -> Result<Vec<LatchrunSessionSummary>, LatchrunError> {
        let data = self.query(&Request::Status { session: None })?;
        let status: StatusData = parse(&data)?;
        let mut sessions = Vec::with_capacity(status.sessions.len());
        for session in status.sessions {
            match self.inspect_session(&session.id) {
                Ok(summary) => sessions.push(summary),
                Err(LatchrunError::UnknownSession(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(sessions)
    }

    fn inspect_session(&self, session: &str) -> Result<LatchrunSessionSummary, LatchrunError> {
        validate_id(session)?;
        summary(self.session_query(&Request::Inspect { session }, session)?)
    }

    fn submit_exact(&self, req: &SubmitExactRequest) -> Result<LatchrunExecOutcome, LatchrunError> {
        validate_submission(req)?;
        if req.working_dir.is_some() {
            return Err(LatchrunError::WorkingDirUnsupported);
        }
        let frame = Request::run(req).encode()?;
        let unavailable = |reason: String| LatchrunExecOutcome::ServiceUnavailable { reason };
        let mut stream = match self.connect() {
            Ok(stream) => stream,
            Err(error @ LatchrunError::ServiceUnavailable(_)) => {
                return Ok(unavailable(error.to_string()));
            }
            Err(error) => return Err(error),
        };
        // The newline is last, so a failed write never delivers a complete request.
        if stream.write_all(&frame).is_err() {
            return Ok(unavailable("the request could not be sent".to_owned()));
        }
        drain(
            req,
            FrameReader::new(stream, self.timeouts.request),
            self.timeouts.run,
        )
    }

    fn operation_status(
        &self,
        session: &str,
        operation_id: &str,
    ) -> Result<OperationStatus, LatchrunError> {
        validate_id(session)?;
        validate_id(operation_id)?;
        let request = Request::Status {
            session: Some(session),
        };
        let data = match self.session_query(&request, session) {
            Ok(data) => data,
            Err(LatchrunError::UnknownSession(_)) => {
                return Ok(OperationStatus::Unknown {
                    reason: "Latchrun no longer knows the session".to_owned(),
                });
            }
            Err(error) => return Err(error),
        };
        let view: SessionView = parse(&data)?;
        Ok(view
            .operations
            .iter()
            .find(|operation| operation.id == operation_id)
            .map_or_else(
                || OperationStatus::Unknown {
                    reason: "Latchrun has no record of the operation".to_owned(),
                },
                operation_state,
            ))
    }
}
