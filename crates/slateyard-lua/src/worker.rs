//! Confined worker subprocess and its supervisor.
//!
//! Protocol (newline-delimited JSON over stdio, every line capped at [`MAX_FRAME_BYTES`]):
//!
//! 1. Supervisor → worker: one [`WorkerInit`].
//! 2. Worker → supervisor: zero or more [`WorkerMessage::Query`], each answered by one
//!    [`SnapshotReply`] line on stdin.
//! 3. Worker → supervisor: one [`WorkerMessage::Done`], then the worker exits.
//!
//! The worker starts with a cleared environment, confines itself with resource limits
//! (and `no_new_privs` on Linux) before reading any script, and never opens sockets or
//! files: every read goes back over its stdio pipe.

use std::cell::RefCell;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use slateyard_model::ScriptPlan;

use crate::LuaRuntimeError;
use crate::sandbox::{ExecutionContext, SnapshotQuery, SnapshotReader, SnapshotReply, run_script};

/// Maximum size of one protocol line in bytes.
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Maximum worker stderr kept for error reports.
const MAX_STDERR_BYTES: usize = 16 * 1024;

/// Extra time the external watchdog grants beyond the in-VM timeout so a clean
/// in-worker timeout normally wins.
const WATCHDOG_GRACE: Duration = Duration::from_millis(250);

/// Error type carried in [`WorkerMessage::Done`].
pub type WorkerError = LuaRuntimeError;

/// First line sent to the worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerInit {
    /// Script, libraries, input, and limits for this run.
    pub context: ExecutionContext,
}

/// Line sent from the worker to the supervisor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum WorkerMessage {
    /// Snapshot read; the supervisor answers with one [`SnapshotReply`] line.
    Query(SnapshotQuery),
    /// Final outcome; the worker exits afterwards.
    Done(Result<ScriptPlan, WorkerError>),
}

/// Entry point of the `slateyard-lua-worker` binary.
#[must_use]
pub fn worker_main() -> ExitCode {
    if let Err(error) = confine_current_process() {
        let _ = writeln!(
            io::stderr(),
            "slateyard-lua-worker: confinement failed: {error}"
        );
        return ExitCode::from(70);
    }
    let stdin = io::stdin().lock();
    let stdout = io::stdout().lock();
    match serve(stdin, stdout) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr(), "slateyard-lua-worker: {error}");
            ExitCode::from(74)
        }
    }
}

/// Apply process confinement before any script runs.
///
/// - `RLIMIT_NOFILE` = 3: no descriptor beyond stdio can be opened.
/// - `RLIMIT_FSIZE` = 0: no file can be written.
/// - `RLIMIT_CORE` = 0: no core dumps leak script data.
/// - `RLIMIT_NPROC` = 0: no new processes or threads.
/// - Linux: `PR_SET_NO_NEW_PRIVS`, so exec can never gain privileges.
///
/// Soft and hard limits are lowered together, so the worker cannot raise them again.
///
/// # Errors
/// Returns the first OS error; the worker then refuses to run.
#[cfg(unix)]
pub fn confine_current_process() -> io::Result<()> {
    use rustix::process::{Resource, Rlimit, setrlimit};

    for (resource, limit) in [
        (Resource::Nofile, 3),
        (Resource::Fsize, 0),
        (Resource::Core, 0),
        (Resource::Nproc, 0),
    ] {
        setrlimit(
            resource,
            Rlimit {
                current: Some(limit),
                maximum: Some(limit),
            },
        )?;
    }
    #[cfg(target_os = "linux")]
    rustix::thread::set_no_new_privs(true)?;
    Ok(())
}

/// Process confinement is only implemented on Unix.
///
/// # Errors
/// Always fails, so the worker refuses to run unconfined.
#[cfg(not(unix))]
pub fn confine_current_process() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "worker confinement requires a Unix platform",
    ))
}

/// Run the worker protocol over the given streams.
///
/// # Errors
/// Returns an I/O error only when the final [`WorkerMessage::Done`] cannot be written.
pub fn serve<R: BufRead, W: Write>(mut input: R, output: W) -> io::Result<()> {
    let output = RefCell::new(output);
    let outcome = match read_frame::<WorkerInit, _>(&mut input) {
        Ok(Some(init)) => {
            let reader = StdioReader {
                input: RefCell::new(input),
                output: &output,
            };
            run_script(&init.context, &reader)
        }
        Ok(None) => Err(LuaRuntimeError::Protocol {
            message: "stdin closed before the init message".to_owned(),
        }),
        Err(error) => Err(error),
    };
    let mut output = output.into_inner();
    write_frame(&mut output, &WorkerMessage::Done(outcome))
}

struct StdioReader<'a, R, W> {
    input: RefCell<R>,
    output: &'a RefCell<W>,
}

impl<R: BufRead, W: Write> SnapshotReader for StdioReader<'_, R, W> {
    fn query(&self, query: SnapshotQuery) -> Result<SnapshotReply, LuaRuntimeError> {
        {
            let mut output = self
                .output
                .try_borrow_mut()
                .map_err(|_| protocol("re-entrant query"))?;
            write_frame(&mut *output, &WorkerMessage::Query(query))
                .map_err(|error| protocol(&format!("could not send query: {error}")))?;
        }
        let mut input = self
            .input
            .try_borrow_mut()
            .map_err(|_| protocol("re-entrant query"))?;
        read_frame::<SnapshotReply, _>(&mut *input)?
            .ok_or_else(|| protocol("supervisor closed stdin while a query was pending"))
    }
}

/// Spawns and supervises `slateyard-lua-worker` processes.
#[derive(Debug, Clone, Copy, Default)]
pub struct WorkerSupervisor;

impl WorkerSupervisor {
    /// Run `ctx` in a fresh confined worker, serving its snapshot reads from `reader`.
    ///
    /// The worker gets a cleared environment, `/` as working directory, and piped stdio
    /// only. A watchdog kills it once `ctx.limits.timeout_ms` (plus a short grace period)
    /// has passed.
    ///
    /// # Errors
    /// Returns the worker's own [`LuaRuntimeError`], [`LuaRuntimeError::Timeout`] when the
    /// watchdog fired, or a protocol/worker error when the process misbehaved.
    pub fn execute(
        worker_binary_path: &Path,
        ctx: &ExecutionContext,
        reader: &dyn SnapshotReader,
    ) -> Result<ScriptPlan, LuaRuntimeError> {
        let mut child = Command::new(worker_binary_path)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| LuaRuntimeError::Worker {
                message: format!("could not start {}: {error}", worker_binary_path.display()),
            })?;
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let child = Arc::new(Mutex::new(child));
        let (Some(stdin), Some(stdout), Some(stderr)) = pipes else {
            kill(&child);
            return Err(LuaRuntimeError::Worker {
                message: "worker stdio pipes are missing".to_owned(),
            });
        };

        let stderr_thread = thread::spawn(move || drain_stderr(stderr));
        let timed_out = Arc::new(AtomicBool::new(false));
        let (finished, finished_rx) = mpsc::channel::<()>();
        let watchdog = {
            let child = Arc::clone(&child);
            let timed_out = Arc::clone(&timed_out);
            let deadline =
                Duration::from_millis(ctx.limits.timeout_ms).saturating_add(WATCHDOG_GRACE);
            thread::spawn(move || {
                if matches!(
                    finished_rx.recv_timeout(deadline),
                    Err(RecvTimeoutError::Timeout)
                ) {
                    timed_out.store(true, Ordering::SeqCst);
                    kill(&child);
                }
            })
        };

        let outcome = converse(stdin, BufReader::new(stdout), ctx, reader);

        // Stop the watchdog, then make sure the worker is gone before returning.
        drop(finished);
        let _ = watchdog.join();
        kill(&child);
        let status = child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .wait()
            .map_err(|error| LuaRuntimeError::Worker {
                message: format!("could not reap worker: {error}"),
            });
        let stderr = stderr_thread.join().unwrap_or_default();

        if timed_out.load(Ordering::SeqCst) {
            return Err(LuaRuntimeError::Timeout {
                timeout_ms: ctx.limits.timeout_ms,
            });
        }
        match outcome {
            Conversation::Done(result) => result,
            Conversation::HostFailed(error) => Err(error),
            Conversation::Broken(message) => {
                let status =
                    status.map_or_else(|error| error.to_string(), |status| status.to_string());
                let stderr = stderr.trim();
                Err(LuaRuntimeError::Worker {
                    message: if stderr.is_empty() {
                        format!("{message} (worker {status})")
                    } else {
                        format!("{message} (worker {status}): {stderr}")
                    },
                })
            }
        }
    }
}

enum Conversation {
    Done(Result<ScriptPlan, LuaRuntimeError>),
    HostFailed(LuaRuntimeError),
    Broken(String),
}

fn converse<R: BufRead>(
    mut stdin: ChildStdin,
    mut stdout: R,
    ctx: &ExecutionContext,
    reader: &dyn SnapshotReader,
) -> Conversation {
    let init = WorkerInit {
        context: ctx.clone(),
    };
    if let Err(error) = write_frame(&mut stdin, &init) {
        return Conversation::Broken(format!("could not send init: {error}"));
    }
    loop {
        match read_frame::<WorkerMessage, _>(&mut stdout) {
            Ok(Some(WorkerMessage::Done(result))) => return Conversation::Done(result),
            Ok(Some(WorkerMessage::Query(query))) => {
                let reply = match reader.query(query) {
                    Ok(reply) => reply,
                    Err(error) => return Conversation::HostFailed(error),
                };
                if let Err(error) = write_frame(&mut stdin, &reply) {
                    return Conversation::Broken(format!("could not send reply: {error}"));
                }
            }
            Ok(None) => return Conversation::Broken("worker exited without a result".to_owned()),
            Err(error) => return Conversation::Broken(error.to_string()),
        }
    }
}

fn kill(child: &Mutex<Child>) {
    // The child may already have exited; that is the outcome we want.
    let _ = child.lock().unwrap_or_else(PoisonError::into_inner).kill();
}

fn drain_stderr(stderr: impl Read) -> String {
    let mut kept = Vec::new();
    let mut limited = stderr.take(u64::try_from(MAX_STDERR_BYTES).unwrap_or(u64::MAX));
    let _ = limited.read_to_end(&mut kept);
    // Keep draining so the worker never blocks on a full stderr pipe.
    let _ = io::copy(&mut limited.into_inner(), &mut io::sink());
    String::from_utf8_lossy(&kept).into_owned()
}

fn protocol(message: &str) -> LuaRuntimeError {
    LuaRuntimeError::Protocol {
        message: message.to_owned(),
    }
}

/// Write one JSON line and flush it.
fn write_frame<T: Serialize, W: Write + ?Sized>(output: &mut W, message: &T) -> io::Result<()> {
    let mut line = serde_json::to_vec(message).map_err(io::Error::other)?;
    if line.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("message exceeds {MAX_FRAME_BYTES} bytes"),
        ));
    }
    line.push(b'\n');
    output.write_all(&line)?;
    output.flush()
}

/// Read one JSON line of at most [`MAX_FRAME_BYTES`]; `Ok(None)` on clean EOF.
fn read_frame<T: DeserializeOwned, R: BufRead + ?Sized>(
    input: &mut R,
) -> Result<Option<T>, LuaRuntimeError> {
    let mut line = Vec::new();
    let cap = u64::try_from(MAX_FRAME_BYTES)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let read = input
        .take(cap)
        .read_until(b'\n', &mut line)
        .map_err(|error| protocol(&format!("read failed: {error}")))?;
    if read == 0 {
        return Ok(None);
    }
    if line.pop() != Some(b'\n') {
        return Err(if line.len() >= MAX_FRAME_BYTES {
            protocol(&format!("message exceeds {MAX_FRAME_BYTES} bytes"))
        } else {
            protocol("stream ended in the middle of a message")
        });
    }
    serde_json::from_slice(&line)
        .map(Some)
        .map_err(|error| protocol(&format!("invalid message: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_reject_oversized_lines() {
        let mut buffer = Vec::new();
        write_frame(&mut buffer, &SnapshotReply::Error("x\ny".to_owned())).unwrap();
        assert_eq!(buffer.last(), Some(&b'\n'));
        assert!(!buffer[..buffer.len() - 1].contains(&b'\n'));
        let mut input = buffer.as_slice();
        let reply: Option<SnapshotReply> = read_frame(&mut input).unwrap();
        assert_eq!(reply, Some(SnapshotReply::Error("x\ny".to_owned())));
        assert_eq!(read_frame::<SnapshotReply, _>(&mut input).unwrap(), None);

        let huge = vec![b'a'; MAX_FRAME_BYTES.saturating_add(10)];
        let err = read_frame::<SnapshotReply, _>(&mut huge.as_slice()).unwrap_err();
        assert!(err.to_string().contains("exceeds"), "{err}");
        let err = read_frame::<SnapshotReply, _>(&mut b"{\"reply\"".as_slice()).unwrap_err();
        assert!(err.to_string().contains("middle"), "{err}");
    }
}
