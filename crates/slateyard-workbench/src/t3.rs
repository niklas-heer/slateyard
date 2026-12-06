//! Runner backed by T3 Code threads, driven through the `t3` command-line interface.
//!
//! A T3 Code thread runs inside the user's T3 Code server, not as a child of this process, so
//! Slateyard's environment never reaches the agent. The initial prompt therefore carries the
//! board, thread, worktree, and lease proof location, and tells the agent how to report back.
//!
//! Messages always travel on standard input (`-`), so no prompt text is ever parsed as a flag
//! and long prompts never hit argument length limits.

use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use slateyard_model::{AttachSpec, RunnerKind, SessionHandle, SessionState};

use crate::error::WorkbenchError;
use crate::runner::{SessionBackend, SessionStartSpec};
use crate::worktree::utf8_path;

/// Program name used when no explicit `t3` path is configured.
pub const DEFAULT_T3_PROGRAM: &str = "t3";

/// Notice sent to a T3 Code thread when its Slateyard lease ends.
pub const T3_STOP_NOTICE: &str =
    "Slateyard lease closed or expired for this attempt. Stop work on this thread.";

/// Messages fetched for a preview.
const PREVIEW_MESSAGES: &str = "4";
/// Messages shown by the attach command.
const ATTACH_MESSAGES: &str = "20";
/// Longest accepted T3 Code thread id.
const MAX_THREAD_ID_LEN: usize = 256;
/// Starting a thread may first have to start the T3 Code server.
const START_TIMEOUT: Duration = Duration::from_mins(2);
/// `thread show`, which `status` waits on: well inside the client's 30 s reply limit.
const SHOW_TIMEOUT: Duration = Duration::from_secs(10);
/// Every other `t3` call: inside the client's 30 s limit, so a stop during `release` fits.
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(10);

/// Runner that starts and steers T3 Code threads with the `t3` CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct T3Backend {
    program: PathBuf,
    base_dir: Option<PathBuf>,
}

impl Default for T3Backend {
    fn default() -> Self {
        Self::new()
    }
}

/// Captured result of one `t3` invocation.
struct T3Output {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

/// `t3 thread show --json`.
#[derive(Debug, Default, Deserialize)]
struct ShowResponse {
    #[serde(default)]
    thread: Option<ShowThread>,
    #[serde(default)]
    messages: Vec<ShowMessage>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShowThread {
    #[serde(default)]
    link: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    settled: bool,
}

#[derive(Debug, Default, Deserialize)]
struct ShowMessage {
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    text: Option<String>,
}

impl T3Backend {
    /// Run `t3` from `PATH` against the default T3 Code data directory.
    #[must_use]
    pub fn new() -> Self {
        Self {
            program: PathBuf::from(DEFAULT_T3_PROGRAM),
            base_dir: None,
        }
    }

    /// Run this `t3` executable instead of the one on `PATH`.
    #[must_use]
    pub fn with_program(mut self, program: impl Into<PathBuf>) -> Self {
        self.program = program.into();
        self
    }

    /// Use this T3 Code data directory (`--base-dir <dir>`, like `T3CODE_HOME`).
    #[must_use]
    pub fn with_base_dir(mut self, base_dir: impl Into<PathBuf>) -> Self {
        self.base_dir = Some(base_dir.into());
        self
    }

    /// The `t3` executable this backend runs.
    #[must_use]
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// The explicit T3 Code data directory, if any.
    #[must_use]
    pub fn base_dir(&self) -> Option<&Path> {
        self.base_dir.as_deref()
    }

    /// `t3 <group> <command> [--base-dir <dir>]`.
    fn command_args(&self, group: &str, command: &str) -> Result<Vec<String>, WorkbenchError> {
        let mut args = vec![group.to_owned(), command.to_owned()];
        if let Some(base_dir) = &self.base_dir {
            args.push("--base-dir".to_owned());
            args.push(utf8_path(base_dir)?);
        }
        Ok(args)
    }

    fn run(
        &self,
        operation: &str,
        args: &[String],
        stdin: Option<&str>,
        timeout: Duration,
    ) -> Result<T3Output, WorkbenchError> {
        run_with_timeout(&self.program, operation, args, stdin, timeout)
    }

    fn run_checked(
        &self,
        operation: &str,
        args: &[String],
        stdin: Option<&str>,
        timeout: Duration,
    ) -> Result<T3Output, WorkbenchError> {
        let output = self.run(operation, args, stdin, timeout)?;
        if output.status.success() {
            Ok(output)
        } else {
            Err(failure(operation, &output))
        }
    }

    /// Register the working directory as a T3 Code project. An existing project is fine.
    fn add_project(&self, spec: &SessionStartSpec) -> Result<(), WorkbenchError> {
        let mut args = self.command_args("project", "add")?;
        args.push("--title".to_owned());
        args.push(format!(
            "slateyard:{}#{}",
            spec.board_name, spec.thread_number
        ));
        args.push(utf8_path(&spec.working_dir)?);
        let output = self.run("project add", &args, None, CALL_TIMEOUT)?;
        if output.status.success() || project_exists(&output) {
            Ok(())
        } else {
            Err(failure("project add", &output))
        }
    }

    /// `t3 thread show --messages <n> --json <thread>`. `Ok(None)` means the thread is gone.
    fn show(
        &self,
        handle: &SessionHandle,
        messages: &str,
    ) -> Result<Option<ShowResponse>, WorkbenchError> {
        let thread_id = require_t3_handle(handle)?;
        let mut args = self.command_args("thread", "show")?;
        args.extend(owned(&["--messages", messages, "--json", thread_id]));
        let output = self.run("thread show", &args, None, SHOW_TIMEOUT)?;
        if !output.status.success() {
            return if thread_is_missing(&output) {
                Ok(None)
            } else {
                Err(failure("thread show", &output))
            };
        }
        let response: ShowResponse =
            serde_json::from_str(output.stdout.trim()).map_err(|error| WorkbenchError::T3 {
                operation: "thread show".to_owned(),
                status: output.status.code(),
                stderr: format!("unreadable JSON: {error}"),
            })?;
        Ok(response.thread.is_some().then_some(response))
    }
}

impl SessionBackend for T3Backend {
    fn kind(&self) -> RunnerKind {
        RunnerKind::T3
    }

    fn start(&self, spec: &SessionStartSpec) -> Result<Option<SessionHandle>, WorkbenchError> {
        if !spec.working_dir.is_dir() {
            return Err(WorkbenchError::InvalidInput(format!(
                "working directory does not exist: {}",
                spec.working_dir.display()
            )));
        }
        let options = &spec.runner_options;
        if !options.options.is_empty() && (options.provider.is_none() || options.model.is_none()) {
            return Err(WorkbenchError::InvalidInput(
                "T3 Code model options need both a provider and a model".to_owned(),
            ));
        }
        let working_dir = utf8_path(&spec.working_dir)?;
        self.add_project(spec)?;

        let mut args = self.command_args("thread", "start")?;
        args.push("--title".to_owned());
        args.push(thread_title(spec));
        if let Some(provider) = &options.provider {
            args.push("--provider".to_owned());
            args.push(provider.clone());
        }
        if let Some(model) = &options.model {
            args.push("--model".to_owned());
            args.push(model.clone());
        }
        for option in &options.options {
            args.push("--option".to_owned());
            args.push(option.clone());
        }
        args.extend(["--json".to_owned(), working_dir, "-".to_owned()]);
        let prompt = initial_prompt(spec)?;
        let output = self.run_checked("thread start", &args, Some(&prompt), START_TIMEOUT)?;
        let (thread_id, link) =
            parse_started(&output.stdout).ok_or_else(|| WorkbenchError::T3 {
                operation: "thread start".to_owned(),
                status: output.status.code(),
                stderr: format!("no thread id in the output: {}", first_line(&output.stdout)),
            })?;
        let mut handle = SessionHandle {
            kind: RunnerKind::T3,
            attempt_id: spec.attempt_id.clone(),
            session_id: thread_id,
            pane_id: None,
            link,
        };
        if handle.link.is_none() {
            // The link is a convenience; a thread that cannot be shown yet still started.
            handle.link = self
                .show(&handle, "0")
                .ok()
                .flatten()
                .and_then(|shown| shown.thread)
                .and_then(|thread| thread.link);
        }
        Ok(Some(handle))
    }

    fn observe(&self, handle: &SessionHandle) -> SessionState {
        match self.show(handle, "0") {
            Ok(None) => SessionState::Missing,
            Ok(Some(response)) => thread_state(&response),
            Err(error) => SessionState::Unknown {
                reason: error.to_string(),
            },
        }
    }

    /// One `thread show` answers both, instead of two `t3` processes per status refresh.
    fn observe_with_preview(
        &self,
        handle: &SessionHandle,
        lines: u16,
    ) -> (SessionState, Option<String>) {
        match self.show(handle, PREVIEW_MESSAGES) {
            Ok(None) => (SessionState::Missing, None),
            Ok(Some(response)) => (
                thread_state(&response),
                Some(format_preview(&response.messages, usize::from(lines))),
            ),
            Err(error) => (
                SessionState::Unknown {
                    reason: error.to_string(),
                },
                None,
            ),
        }
    }

    fn preview(&self, handle: &SessionHandle, lines: u16) -> Result<String, WorkbenchError> {
        let response = self.show(handle, PREVIEW_MESSAGES)?.ok_or_else(|| {
            WorkbenchError::T3ThreadMissing {
                thread_id: handle.session_id.clone(),
            }
        })?;
        Ok(format_preview(&response.messages, usize::from(lines)))
    }

    fn attach_command(&self, handle: &SessionHandle) -> Result<AttachSpec, WorkbenchError> {
        let thread_id = require_t3_handle(handle)?;
        let mut args = self.command_args("thread", "show")?;
        args.extend(owned(&["--messages", ATTACH_MESSAGES, thread_id]));
        Ok(AttachSpec {
            program: utf8_path(&self.program)?,
            args,
        })
    }

    /// Queue the lease notice on a thread that may still act on it. A thread that has
    /// already settled or no longer exists is left alone: queueing a message would wake it
    /// for a turn that has nothing to do.
    fn request_stop(&self, handle: &SessionHandle) -> Result<(), WorkbenchError> {
        if matches!(
            self.observe(handle),
            SessionState::Exited { .. } | SessionState::Missing
        ) {
            return Ok(());
        }
        match self.send_message(handle, T3_STOP_NOTICE) {
            Ok(()) | Err(WorkbenchError::T3ThreadMissing { .. }) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Queue a message on the thread. A busy thread receives it as its next turn; nothing
    /// is interrupted. A thread that no longer exists is [`WorkbenchError::T3ThreadMissing`].
    fn send_message(&self, handle: &SessionHandle, message: &str) -> Result<(), WorkbenchError> {
        let thread_id = require_t3_handle(handle)?;
        if message.trim().is_empty() {
            return Err(WorkbenchError::InvalidInput(
                "a message for the T3 Code thread must not be empty".to_owned(),
            ));
        }
        let mut args = self.command_args("thread", "send")?;
        args.extend(owned(&["--json", thread_id, "-"]));
        let output = self.run("thread send", &args, Some(message), CALL_TIMEOUT)?;
        if output.status.success() {
            Ok(())
        } else if thread_is_missing(&output) {
            Err(WorkbenchError::T3ThreadMissing {
                thread_id: thread_id.to_owned(),
            })
        } else {
            Err(failure("thread send", &output))
        }
    }

    fn check_available(&self) -> Result<String, WorkbenchError> {
        let output = self.run_checked("--version", &owned(&["--version"]), None, CALL_TIMEOUT)?;
        Ok(output.stdout.trim().to_owned())
    }
}

/// Title of the new T3 Code thread: `<board>#<n>: <thread title>`.
fn thread_title(spec: &SessionStartSpec) -> String {
    let prefix = format!("{}#{}", spec.board_name, spec.thread_number);
    match spec.thread_title.as_deref().map(str::trim) {
        Some(title) if !title.is_empty() => format!("{prefix}: {title}"),
        _ => prefix,
    }
}

/// The first message of the T3 Code thread: the caller's request followed by the Slateyard
/// context the agent needs to work on and report back to the board.
///
/// # Errors
/// Returns [`WorkbenchError::InvalidInput`] if a path is not valid UTF-8.
pub fn initial_prompt(spec: &SessionStartSpec) -> Result<String, WorkbenchError> {
    let number = spec.thread_number;
    let title = spec
        .thread_title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty());
    let request = if spec.command.is_empty() {
        title.map_or_else(
            || format!("Work on Slateyard thread #{number}."),
            |title| format!("Work on Slateyard thread #{number}: {title}"),
        )
    } else {
        spec.command.join(" ")
    };
    let working_dir = utf8_path(&spec.working_dir)?;
    let proof_path = utf8_path(&spec.proof_path)?;
    let mut exports = vec![
        format!("SLATEYARD_AGENT={}", shell_quote(&spec.actor)),
        format!("SLATEYARD_BOARD={}", shell_quote(&spec.board_name)),
        format!("SLATEYARD_THREAD={number}"),
        format!("SLATEYARD_PROOF_PATH={}", shell_quote(&proof_path)),
    ];
    let mut prompt = format!("{request}\n\n## Slateyard context\n\n");
    // Writing into a `String` cannot fail.
    let _ = writeln!(prompt, "- Board: {}", spec.board_name);
    let _ = match title {
        Some(title) => writeln!(prompt, "- Thread: #{number} {title}"),
        None => writeln!(prompt, "- Thread: #{number}"),
    };
    let _ = writeln!(prompt, "- Attempt: {}", spec.attempt_id);
    let _ = writeln!(prompt, "- Lease holder: {}", spec.actor);
    let _ = writeln!(prompt, "- Worktree: {working_dir}");
    let _ = writeln!(prompt, "- SLATEYARD_PROOF_PATH: {proof_path}");
    if let Some(socket) = &spec.socket_path {
        let socket = utf8_path(socket)?;
        let _ = writeln!(prompt, "- SLATEYARD_SOCKET: {socket}");
        exports.push(format!("SLATEYARD_SOCKET={}", shell_quote(&socket)));
    }
    let _ = write!(
        prompt,
        "\nWork only inside the worktree. Before running `slateyard`, export:\n\n    \
         export {}\n\n\
         Report progress with `slateyard post {number} status --data '{{\"state\":\"...\"}}'`, \
         results with `slateyard post {number} result --data '{{...}}'`, and a summary with \
         `slateyard post {number} handoff --data '{{\"summary\":\"...\"}}'`. \
         When the task is complete, commit your work and run \
         `slateyard release {number} --done`; run `slateyard release {number}` to hand it \
         back unfinished.",
        exports.join(" ")
    );
    Ok(prompt)
}

/// Wrap `text` in single quotes for a POSIX shell when it needs quoting.
fn shell_quote(text: &str) -> String {
    let plain = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '@'));
    if plain {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// Extract the thread id and optional link from `t3 thread start --json` output.
///
/// Accepts `{"threadId": ...}`, `{"thread": {"threadId": ..., "link": ...}}`, `{"id": ...}`,
/// and, as a fallback, a bare thread id.
fn parse_started(stdout: &str) -> Option<(String, Option<String>)> {
    let trimmed = stdout.trim();
    let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return valid_thread_id(trimmed).then(|| (trimmed.to_owned(), None));
    };
    let text = |value: Option<&serde_json::Value>, key: &str| {
        value
            .and_then(|object| object.get(key))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    let nested = value.get("thread");
    let id = text(Some(&value), "threadId")
        .or_else(|| text(nested, "threadId"))
        .or_else(|| text(Some(&value), "id"))
        .or_else(|| text(nested, "id"))
        .or_else(|| value.as_str().map(str::to_owned))
        .filter(|id| valid_thread_id(id))?;
    let link = text(Some(&value), "link").or_else(|| text(nested, "link"));
    Some((id, link))
}

/// Thread ids are opaque, but never empty, never flags, and never contain whitespace.
fn valid_thread_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_THREAD_ID_LEN
        && !id.starts_with('-')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.' | '%'))
}

fn require_t3_handle(handle: &SessionHandle) -> Result<&str, WorkbenchError> {
    if handle.kind != RunnerKind::T3 {
        return Err(WorkbenchError::InvalidInput(format!(
            "session {} belongs to runner {}, not t3",
            handle.session_id,
            handle.kind.as_str()
        )));
    }
    if !valid_thread_id(&handle.session_id) {
        return Err(WorkbenchError::InvalidInput(format!(
            "`{}` is not a T3 Code thread id",
            handle.session_id
        )));
    }
    Ok(&handle.session_id)
}

/// Map a shown thread onto a [`SessionState`].
fn thread_state(response: &ShowResponse) -> SessionState {
    let Some(thread) = &response.thread else {
        return SessionState::Missing;
    };
    let failed = response.error.is_some();
    let status = thread
        .status
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match status.as_str() {
        "running" | "queued" | "starting" | "active" | "waiting" | "pending" | "busy" => {
            SessionState::Alive
        }
        "idle" | "completed" | "settled" | "done" => SessionState::Exited {
            code: Some(i32::from(failed)),
        },
        "failed" | "error" | "cancelled" | "canceled" | "interrupted" => {
            SessionState::Exited { code: Some(1) }
        }
        _ if thread.settled => SessionState::Exited {
            code: Some(i32::from(failed)),
        },
        "" => SessionState::Unknown {
            reason: "T3 Code reported no thread status".to_owned(),
        },
        other => SessionState::Unknown {
            reason: format!("unrecognized T3 Code thread status `{other}`"),
        },
    }
}

/// `[role] text` blocks, keeping the last `limit` non-blank lines.
fn format_preview(messages: &[ShowMessage], limit: usize) -> String {
    let lines: Vec<String> = messages
        .iter()
        .filter_map(|message| {
            let text = message.text.as_deref()?.trim();
            (!text.is_empty()).then(|| {
                let role = message.role.as_deref().unwrap_or("message");
                format!("[{role}] {text}")
            })
        })
        .flat_map(|block| {
            block
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect();
    let skip = lines.len().saturating_sub(limit);
    lines.into_iter().skip(skip).collect::<Vec<_>>().join("\n")
}

/// `t3` reports a missing thread on standard error and exits with a failure.
fn thread_is_missing(output: &T3Output) -> bool {
    let text = format!("{}\n{}", output.stderr, output.stdout).to_ascii_lowercase();
    [
        "no longer available",
        "not found",
        "notfound",
        "does not exist",
        "unknown thread",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

fn project_exists(output: &T3Output) -> bool {
    let text = format!("{}\n{}", output.stderr, output.stdout).to_ascii_lowercase();
    text.contains("already exists") || text.contains("alreadyexists")
}

fn failure(operation: &str, output: &T3Output) -> WorkbenchError {
    let detail = if output.stderr.trim().is_empty() {
        &output.stdout
    } else {
        &output.stderr
    };
    WorkbenchError::T3 {
        operation: operation.to_owned(),
        status: output.status.code(),
        stderr: first_line(detail),
    }
}

/// The first non-blank line: `t3` follows its error message with a stack trace.
fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_owned()
}

fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

/// Run `program` with a literal argument vector, feeding `stdin` and capturing both output
/// streams, and kill it if it outlives `timeout`.
///
/// Output pipes are drained on their own threads so a chatty child never blocks, and are
/// awaited only until the deadline: a background process `t3` spawned and that inherited
/// the pipes cannot stall the caller.
fn run_with_timeout(
    program: &Path,
    operation: &str,
    args: &[String],
    stdin: Option<&str>,
    timeout: Duration,
) -> Result<T3Output, WorkbenchError> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| WorkbenchError::Spawn {
            program: program.display().to_string(),
            source,
        })?;
    if let (Some(mut pipe), Some(body)) = (child.stdin.take(), stdin) {
        let body = body.to_owned();
        // Dropping the pipe at the end of the thread closes the child's standard input.
        thread::spawn(move || {
            let _ = pipe.write_all(body.as_bytes());
        });
    }
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = Instant::now().checked_add(timeout);
    let timed_out = || WorkbenchError::T3Timeout {
        operation: operation.to_owned(),
        seconds: timeout.as_secs(),
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(source) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(WorkbenchError::Spawn {
                    program: program.display().to_string(),
                    source,
                });
            }
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(timed_out());
        }
        thread::sleep(POLL);
    };
    let collect = |receiver: mpsc::Receiver<String>| {
        let remaining = deadline
            .map_or(Duration::ZERO, |deadline| {
                deadline.saturating_duration_since(Instant::now())
            })
            .max(POLL);
        receiver.recv_timeout(remaining).unwrap_or_default()
    };
    Ok(T3Output {
        status,
        stdout: collect(stdout),
        stderr: collect(stderr),
    })
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    if let Some(mut pipe) = pipe {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            let _ = sender.send(String::from_utf8_lossy(&bytes).into_owned());
        });
    } else {
        let _ = sender.send(String::new());
    }
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(status: &str, settled: bool, error: Option<serde_json::Value>) -> ShowResponse {
        ShowResponse {
            thread: Some(ShowThread {
                link: None,
                status: Some(status.to_owned()),
                settled,
            }),
            messages: Vec::new(),
            error,
        }
    }

    #[test]
    fn started_output_shapes_are_all_understood() {
        assert_eq!(
            parse_started(r#"{"threadId":"abc-1"}"#),
            Some(("abc-1".to_owned(), None))
        );
        assert_eq!(
            parse_started(r#"{"thread":{"threadId":"abc-2","link":"https://x/abc-2"}}"#),
            Some(("abc-2".to_owned(), Some("https://x/abc-2".to_owned())))
        );
        assert_eq!(
            parse_started(r#"{"id":"abc-3","link":"https://x/abc-3"}"#),
            Some(("abc-3".to_owned(), Some("https://x/abc-3".to_owned())))
        );
        assert_eq!(parse_started("  abc-4\n"), Some(("abc-4".to_owned(), None)));
        assert_eq!(parse_started(r#"{"ok":true}"#), None);
        assert_eq!(parse_started("two words"), None);
        assert_eq!(parse_started("--flag"), None);
        assert_eq!(parse_started(""), None);
    }

    #[test]
    fn thread_statuses_map_onto_session_states() {
        assert_eq!(
            thread_state(&shown("running", false, None)),
            SessionState::Alive
        );
        assert_eq!(
            thread_state(&shown("Waiting", false, None)),
            SessionState::Alive
        );
        assert_eq!(
            thread_state(&shown("idle", false, None)),
            SessionState::Exited { code: Some(0) }
        );
        assert_eq!(
            thread_state(&shown("completed", false, Some(serde_json::json!("boom")))),
            SessionState::Exited { code: Some(1) }
        );
        assert_eq!(
            thread_state(&shown("cancelled", false, None)),
            SessionState::Exited { code: Some(1) }
        );
        assert_eq!(
            thread_state(&shown("archived", true, None)),
            SessionState::Exited { code: Some(0) }
        );
        assert!(matches!(
            thread_state(&shown("mystery", false, None)),
            SessionState::Unknown { .. }
        ));
        assert_eq!(
            thread_state(&ShowResponse::default()),
            SessionState::Missing
        );
    }

    #[test]
    fn preview_keeps_the_last_non_blank_lines() {
        let messages = vec![
            ShowMessage {
                role: Some("user".to_owned()),
                text: Some("Fix the bug".to_owned()),
            },
            ShowMessage {
                role: Some("assistant".to_owned()),
                text: Some("Looking.\n\nFound it.\nFixed.".to_owned()),
            },
            ShowMessage {
                role: None,
                text: Some("   ".to_owned()),
            },
        ];
        assert_eq!(
            format_preview(&messages, 10),
            "[user] Fix the bug\n[assistant] Looking.\nFound it.\nFixed."
        );
        assert_eq!(format_preview(&messages, 2), "Found it.\nFixed.");
        assert_eq!(format_preview(&messages, 0), "");
    }

    #[test]
    fn shell_quoting_is_minimal_and_safe() {
        assert_eq!(shell_quote("/tmp/a.json"), "/tmp/a.json");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn thread_ids_reject_flags_and_whitespace() {
        assert!(valid_thread_id("c7e716b4-2656-43cc-8cd0-5db22dd70e14"));
        assert!(!valid_thread_id("-rf"));
        assert!(!valid_thread_id("a b"));
        assert!(!valid_thread_id(""));
    }
}
