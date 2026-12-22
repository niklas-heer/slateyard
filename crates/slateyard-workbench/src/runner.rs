//! Pluggable terminal session runners.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::Duration;

use slateyard_model::{
    AttachSpec, AttemptId, RunnerKind, RunnerOptions, SessionHandle, SessionState, ThreadNumber,
};

use crate::error::WorkbenchError;
use crate::worktree::{sanitize_board_name, utf8_path, validate_attempt_id};

/// Name of the dedicated tmux server socket used in production.
pub const DEFAULT_TMUX_SOCKET: &str = "slateyard";

/// How often a repeatable tmux command is sent while servers keep exiting under it.
const SERVER_EXIT_ATTEMPTS: u32 = 5;

/// Pause between those attempts.
const SERVER_EXIT_PAUSE: Duration = Duration::from_millis(20);

/// Lifetime in seconds of a hold session that nobody released.
const HOLD_SECONDS: &str = "60";

const PANE_FORMAT: &str = "#{session_name}\t#{pane_id}\t#{pane_dead}\t#{pane_dead_status}";

/// Everything needed to start the runner session of one attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStartSpec {
    /// Board name, exported as `SLATEYARD_BOARD`.
    pub board_name: String,
    /// Board-local thread number, exported as `SLATEYARD_THREAD`.
    pub thread_number: ThreadNumber,
    /// Unique attempt ULID.
    pub attempt_id: AttemptId,
    /// Actor label, exported as `SLATEYARD_AGENT`.
    pub actor: String,
    /// Existing directory the session starts in.
    pub working_dir: PathBuf,
    /// Lease proof location, exported as `SLATEYARD_PROOF_PATH`.
    pub proof_path: PathBuf,
    /// Optional daemon Unix socket path, exported as `SLATEYARD_SOCKET`.
    pub socket_path: Option<PathBuf>,
    /// Literal argument vector to run; empty starts the default shell. The T3 Code runner
    /// joins it with spaces into the request at the top of the thread's first message.
    pub command: Vec<String>,
    /// Runner-specific launch options (T3 Code provider, model, and model options).
    pub runner_options: RunnerOptions,
    /// Title of the Slateyard thread, when known.
    pub thread_title: Option<String>,
}

/// A terminal session backend that hosts and observes agent processes.
pub trait SessionBackend: Send + Sync {
    /// Which runner this backend implements.
    fn kind(&self) -> RunnerKind;

    /// Start the session for an attempt. `None` means the backend hosts nothing.
    ///
    /// # Errors
    /// Returns a [`WorkbenchError`] if the session cannot be started.
    fn start(&self, spec: &SessionStartSpec) -> Result<Option<SessionHandle>, WorkbenchError>;

    /// Observe a session. Never fails; ambiguity is [`SessionState::Unknown`].
    fn observe(&self, handle: &SessionHandle) -> SessionState;

    /// Return up to `lines` trailing lines of the session's terminal output.
    ///
    /// # Errors
    /// Returns a [`WorkbenchError`] if the session cannot be read.
    fn preview(&self, handle: &SessionHandle, lines: u16) -> Result<String, WorkbenchError>;

    /// Observe a session and, while it is alive or kept after exiting, read up to `lines`
    /// trailing lines of its output. Backends that can answer both with one call override
    /// this; a preview that cannot be read is `None`.
    fn observe_with_preview(
        &self,
        handle: &SessionHandle,
        lines: u16,
    ) -> (SessionState, Option<String>) {
        let state = self.observe(handle);
        let preview = matches!(state, SessionState::Alive | SessionState::Exited { .. })
            .then(|| self.preview(handle, lines).ok())
            .flatten();
        (state, preview)
    }

    /// Return the command that attaches a user's terminal to the session.
    ///
    /// # Errors
    /// Returns a [`WorkbenchError`] if the backend cannot attach to this handle.
    fn attach_command(&self, handle: &SessionHandle) -> Result<AttachSpec, WorkbenchError>;

    /// Ask the session to stop. A session that is already gone counts as success.
    ///
    /// # Errors
    /// Returns a [`WorkbenchError`] if the session may still be running.
    fn request_stop(&self, handle: &SessionHandle) -> Result<(), WorkbenchError>;

    /// Deliver a message to the agent working in the session, without interrupting it.
    ///
    /// # Errors
    /// Returns [`WorkbenchError::Unsupported`] for backends that cannot steer their session,
    /// and another [`WorkbenchError`] if the message could not be delivered.
    fn send_message(&self, handle: &SessionHandle, message: &str) -> Result<(), WorkbenchError> {
        let _ = (handle, message);
        Err(WorkbenchError::Unsupported {
            runner: self.kind(),
            operation: "send",
        })
    }

    /// Check the backend's dependencies and return a version description.
    ///
    /// # Errors
    /// Returns a [`WorkbenchError`] if the backend is not usable.
    fn check_available(&self) -> Result<String, WorkbenchError>;
}

/// Self-managed mode: an already running agent works without a hosted terminal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NoneBackend;

impl SessionBackend for NoneBackend {
    fn kind(&self) -> RunnerKind {
        RunnerKind::None
    }

    fn start(&self, _spec: &SessionStartSpec) -> Result<Option<SessionHandle>, WorkbenchError> {
        Ok(None)
    }

    fn observe(&self, _handle: &SessionHandle) -> SessionState {
        SessionState::Missing
    }

    fn preview(&self, _handle: &SessionHandle, _lines: u16) -> Result<String, WorkbenchError> {
        Err(WorkbenchError::Unsupported {
            runner: RunnerKind::None,
            operation: "preview",
        })
    }

    fn attach_command(&self, _handle: &SessionHandle) -> Result<AttachSpec, WorkbenchError> {
        Err(WorkbenchError::Unsupported {
            runner: RunnerKind::None,
            operation: "attach",
        })
    }

    fn request_stop(&self, _handle: &SessionHandle) -> Result<(), WorkbenchError> {
        Ok(())
    }

    fn check_available(&self) -> Result<String, WorkbenchError> {
        Ok(RunnerKind::None.as_str().to_owned())
    }
}

/// Return the tmux session name for an attempt: `sy-<board>-<thread>-<attempt>`.
///
/// The name is known before launch, so a caller can reconcile a start whose
/// outcome it never learned.
///
/// # Errors
/// Returns [`WorkbenchError::InvalidInput`] for an unusable board name or attempt id.
pub fn tmux_session_name(
    board_name: &str,
    thread_number: ThreadNumber,
    attempt_id: &AttemptId,
) -> Result<String, WorkbenchError> {
    let board = sanitize_board_name(board_name)?;
    let attempt = validate_attempt_id(attempt_id)?;
    Ok(format!("sy-{board}-{thread_number}-{attempt}"))
}

/// Runner backed by a dedicated tmux server, separate from the user's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxBackend {
    socket_name: String,
    config_file: Option<PathBuf>,
}

impl Default for TmuxBackend {
    fn default() -> Self {
        Self::new()
    }
}

/// One row of `list-panes -a`.
struct Pane {
    id: String,
    dead: bool,
    exit_code: Option<i32>,
}

impl TmuxBackend {
    /// Use the production socket, [`DEFAULT_TMUX_SOCKET`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_socket_name(DEFAULT_TMUX_SOCKET)
    }

    /// Use a specific tmux server socket name (`tmux -L <name>`).
    #[must_use]
    pub fn with_socket_name(socket_name: impl Into<String>) -> Self {
        Self {
            socket_name: socket_name.into(),
            config_file: None,
        }
    }

    /// Load this configuration file instead of the user's when starting the server
    /// (`tmux -f <path>`). Pass `/dev/null` for a configuration-free server.
    #[must_use]
    pub fn config_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.config_file = Some(path.into());
        self
    }

    /// Return the tmux server socket name.
    #[must_use]
    pub fn socket_name(&self) -> &str {
        &self.socket_name
    }

    fn tmux(&self, args: &[String]) -> Result<Output, WorkbenchError> {
        let mut command = Command::new("tmux");
        // `-u` keeps tmux from replacing the tab separators in non-UTF-8 locales.
        command.arg("-u").arg("-L").arg(&self.socket_name);
        if let Some(config) = &self.config_file {
            command.arg("-f").arg(config);
        }
        command
            .args(args)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .stdin(Stdio::null())
            .output()
            .map_err(spawn_error)
    }

    fn tmux_checked(&self, args: &[String]) -> Result<Output, WorkbenchError> {
        let output = self.tmux(args)?;
        if output.status.success() {
            Ok(output)
        } else {
            Err(failure(args.first().map_or("", String::as_str), &output))
        }
    }

    /// Run a command that is safe to repeat, again if the server exited underneath it.
    ///
    /// A tmux server exits with its last session. A client that connects at that moment is
    /// dropped unanswered, and the next one finds no server or starts a new one. The dropped
    /// client cannot tell whether its command ran, so never send an agent's command this way.
    fn tmux_repeatable(&self, args: &[String]) -> Result<Output, WorkbenchError> {
        for _ in 1..SERVER_EXIT_ATTEMPTS {
            let output = self.tmux(args)?;
            if output.status.success() || !server_exited(&String::from_utf8_lossy(&output.stderr)) {
                return Ok(output);
            }
            thread::sleep(SERVER_EXIT_PAUSE);
        }
        self.tmux(args)
    }

    /// Start a placeholder session, so the server cannot exit for lack of sessions while the
    /// agent's session starts. It ends by itself if this process dies before releasing it.
    fn hold_server(&self, attempt_id: &AttemptId) -> Result<String, WorkbenchError> {
        // The process id keeps a restarted daemon clear of its predecessor's hold.
        let name = format!("sy-hold-{attempt_id}-{}", std::process::id());
        let output = self.tmux_repeatable(&owned(&[
            "new-session",
            "-d",
            "-s",
            &name,
            "-c",
            "/",
            "--",
            "sleep",
            HOLD_SECONDS,
        ]))?;
        if output.status.success() {
            Ok(name)
        } else {
            Err(failure("new-session", &output))
        }
    }

    /// Find the pane a handle refers to. `Ok(None)` means it no longer exists.
    ///
    /// Listing every pane and matching on both session name and pane id avoids
    /// tmux's prefix matching and pane ids reused after a server restart.
    fn find_pane(&self, handle: &SessionHandle) -> Result<Option<Pane>, WorkbenchError> {
        require_tmux_handle(handle)?;
        let args = owned(&["list-panes", "-a", "-F", PANE_FORMAT]);
        let output = self.tmux_repeatable(&args)?;
        if !output.status.success() {
            return if server_is_absent(&String::from_utf8_lossy(&output.stderr)) {
                Ok(None)
            } else {
                Err(failure("list-panes", &output))
            };
        }
        let listing = String::from_utf8_lossy(&output.stdout);
        Ok(listing.lines().find_map(|line| {
            let mut fields = line.split('\t');
            let session = fields.next()?;
            let id = fields.next()?;
            let dead = fields.next()? == "1";
            let exit_code = fields.next().and_then(|code| code.parse().ok());
            let wanted_pane = handle.pane_id.as_deref().is_none_or(|pane| pane == id);
            (session == handle.session_id && wanted_pane).then(|| Pane {
                id: id.to_owned(),
                dead,
                exit_code,
            })
        }))
    }

    fn new_session_args(
        spec: &SessionStartSpec,
        name: &str,
    ) -> Result<Vec<String>, WorkbenchError> {
        if !spec.working_dir.is_dir() {
            // tmux would silently fall back to another directory.
            return Err(WorkbenchError::InvalidInput(format!(
                "working directory does not exist: {}",
                spec.working_dir.display()
            )));
        }
        // tmux expands formats in `-c`, including `#(command)`; `##` is a literal `#`.
        let working_dir = utf8_path(&spec.working_dir)?.replace('#', "##");
        let proof_path = utf8_path(&spec.proof_path)?;
        let mut args = owned(&["new-session", "-d", "-s", name, "-c"]);
        args.push(literal(&working_dir));
        let mut environment = vec![
            ("SLATEYARD_BOARD", spec.board_name.clone()),
            ("SLATEYARD_THREAD", spec.thread_number.to_string()),
            ("SLATEYARD_AGENT", spec.actor.clone()),
            ("SLATEYARD_PROOF_PATH", proof_path),
        ];
        if let Some(socket_path) = &spec.socket_path {
            environment.push(("SLATEYARD_SOCKET", utf8_path(socket_path)?));
        }
        for (key, value) in environment {
            args.push("-e".to_owned());
            args.push(literal(&format!("{key}={value}")));
        }
        args.extend(owned(&["-P", "-F", "#{session_name}\t#{pane_id}"]));

        if let Some((program, rest)) = spec.command.split_first() {
            args.push("--".to_owned());
            if rest.is_empty() {
                // tmux hands a lone argument to a shell for interpretation. This
                // fixed trampoline receives it as `$0` and executes it verbatim.
                args.extend(owned(&["/bin/sh", "-c", r#"exec "$0" "$@""#]));
            }
            args.push(literal(program));
            args.extend(rest.iter().map(|arg| literal(arg)));
            // Same command queue as `new-session`, so even a command that exits
            // immediately cannot be reaped before the option is in place.
            args.push(";".to_owned());
            args.extend(owned(&["set-option", "-w", "-t"]));
            args.push(format!("={name}:"));
            args.extend(owned(&["remain-on-exit", "on"]));
        }
        Ok(args)
    }
}

impl SessionBackend for TmuxBackend {
    fn kind(&self) -> RunnerKind {
        RunnerKind::Tmux
    }

    fn start(&self, spec: &SessionStartSpec) -> Result<Option<SessionHandle>, WorkbenchError> {
        let name = tmux_session_name(&spec.board_name, spec.thread_number, &spec.attempt_id)?;
        let args = Self::new_session_args(spec, &name)?;
        let hold = self.hold_server(&spec.attempt_id)?;
        // Sent exactly once: repeating it could start the agent's command twice.
        let started = self.tmux(&args);
        // Best effort: a hold that cannot be stopped here ends by itself.
        let _ = self.tmux(&owned(&["kill-session", "-t", &format!("={hold}")]));
        let output = started?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        // `-P` prints only once `new-session` has created the session.
        let pane_id = stdout
            .lines()
            .find_map(|line| line.split_once('\t'))
            .filter(|(session, pane)| *session == name && pane.starts_with('%'))
            .map(|(_, pane)| pane.to_owned());
        let created = pane_id.is_some();
        let handle = SessionHandle {
            kind: RunnerKind::Tmux,
            attempt_id: spec.attempt_id.clone(),
            session_id: name,
            pane_id,
            link: None,
        };
        if output.status.success() && created {
            return Ok(Some(handle));
        }
        if created {
            // A later command in the queue failed: do not leave an unreported session.
            self.request_stop(&handle)?;
        }
        Err(failure("new-session", &output))
    }

    fn observe(&self, handle: &SessionHandle) -> SessionState {
        match self.find_pane(handle) {
            Ok(None) => SessionState::Missing,
            Ok(Some(pane)) if pane.dead => SessionState::Exited {
                code: pane.exit_code,
            },
            Ok(Some(_)) => SessionState::Alive,
            Err(error) => SessionState::Unknown {
                reason: error.to_string(),
            },
        }
    }

    fn preview(&self, handle: &SessionHandle, lines: u16) -> Result<String, WorkbenchError> {
        let pane = self
            .find_pane(handle)?
            .ok_or_else(|| WorkbenchError::Tmux {
                operation: "capture-pane".to_owned(),
                status: None,
                stderr: format!("session {} no longer exists", handle.session_id),
            })?;
        let start = format!("-{lines}");
        let output = self.tmux_checked(&owned(&[
            "capture-pane",
            "-p",
            "-t",
            &pane.id,
            "-S",
            &start,
        ]))?;
        Ok(tail_lines(
            &String::from_utf8_lossy(&output.stdout),
            usize::from(lines),
        ))
    }

    fn attach_command(&self, handle: &SessionHandle) -> Result<AttachSpec, WorkbenchError> {
        require_tmux_handle(handle)?;
        Ok(AttachSpec {
            program: "tmux".to_owned(),
            args: owned(&[
                "-L",
                &self.socket_name,
                "attach-session",
                "-t",
                &handle.session_id,
            ]),
        })
    }

    fn request_stop(&self, handle: &SessionHandle) -> Result<(), WorkbenchError> {
        require_tmux_handle(handle)?;
        // `=` demands an exact match, so a missing session never hits a namesake.
        let target = format!("={}", handle.session_id);
        let output = self.tmux(&owned(&["kill-session", "-t", &target]))?;
        if output.status.success() {
            return Ok(());
        }
        // Whatever the message, success means no pane of this session remains.
        let session = SessionHandle {
            pane_id: None,
            ..handle.clone()
        };
        match self.find_pane(&session) {
            Ok(None) => Ok(()),
            Ok(Some(_)) | Err(_) => Err(failure("kill-session", &output)),
        }
    }

    fn check_available(&self) -> Result<String, WorkbenchError> {
        let output = Command::new("tmux")
            .arg("-V")
            .stdin(Stdio::null())
            .output()
            .map_err(spawn_error)?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
        } else {
            Err(failure("-V", &output))
        }
    }
}

fn require_tmux_handle(handle: &SessionHandle) -> Result<(), WorkbenchError> {
    if handle.kind == RunnerKind::Tmux {
        Ok(())
    } else {
        Err(WorkbenchError::InvalidInput(format!(
            "session {} belongs to runner {}, not tmux",
            handle.session_id,
            handle.kind.as_str()
        )))
    }
}

fn spawn_error(source: std::io::Error) -> WorkbenchError {
    WorkbenchError::Spawn {
        program: "tmux".to_owned(),
        source,
    }
}

fn failure(operation: &str, output: &Output) -> WorkbenchError {
    WorkbenchError::Tmux {
        operation: operation.to_owned(),
        status: output.status.code(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    }
}

/// Messages tmux prints when no server listens on the socket.
fn server_is_absent(stderr: &str) -> bool {
    stderr.contains("no server running")
        || (stderr.contains("error connecting to") && stderr.contains("No such file or directory"))
}

/// Messages of a tmux client whose server went away: "server exited unexpectedly" when the
/// connection just closed ("lost server" in older versions), "server exited" on a shutdown.
fn server_exited(stderr: &str) -> bool {
    stderr.contains("server exited") || stderr.contains("lost server")
}

/// Escape a trailing `;`, which tmux would otherwise treat as a command separator.
fn literal(argument: &str) -> String {
    argument
        .strip_suffix(';')
        .map_or_else(|| argument.to_owned(), |head| format!(r"{head}\;"))
}

fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

/// Drop the blank rows below the cursor, then keep the last `limit` lines.
fn tail_lines(capture: &str, limit: usize) -> String {
    let mut kept: Vec<&str> = capture.trim_end().lines().rev().take(limit).collect();
    kept.reverse();
    kept.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailing_semicolons_are_escaped() {
        assert_eq!(literal(";"), r"\;");
        assert_eq!(literal("a;"), r"a\;");
        assert_eq!(literal(r"a\;"), r"a\\;");
        assert_eq!(literal("a;b"), "a;b");
    }

    #[test]
    fn preview_keeps_the_last_non_blank_lines() {
        assert_eq!(tail_lines("a\nb\nc\n\n\n", 2), "b\nc");
        assert_eq!(tail_lines("a\n", 10), "a");
        assert_eq!(tail_lines("a\n", 0), "");
    }
}
