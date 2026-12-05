//! Latchrun's newline-delimited JSON protocol, limited to the calls Slateyard makes.

use std::{
    io::{self, BufRead, BufReader, Read},
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{LatchrunError, SubmitExactRequest};

/// Largest frame Latchrun sends or accepts, excluding the newline.
pub const MAX_FRAME: usize = 1_048_576;

/// Latchrun serializes the tag first, so output is recognizable before its payload.
const OUTPUT_PREFIX: &[u8] = br#"{"type":"output","#;

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request<'a> {
    Ping {},
    Status {
        session: Option<&'a str>,
    },
    Inspect {
        session: &'a str,
    },
    Run {
        session: &'a str,
        operation: &'a str,
        argv: &'a [String],
        input: &'static str,
        origin: &'static str,
    },
}

impl<'a> Request<'a> {
    pub fn run(request: &'a SubmitExactRequest) -> Self {
        Self::Run {
            session: &request.session,
            operation: &request.operation_id,
            argv: &request.argv,
            input: "null",
            // Latchrun accepts only `cli` and `mcp`; `mcp` is its agent-driven origin.
            origin: "mcp",
        }
    }

    /// The complete frame, newline included, so it can be sent in one write.
    pub fn encode(&self) -> Result<Vec<u8>, LatchrunError> {
        let mut bytes = serde_json::to_vec(self)
            .map_err(|_| LatchrunError::InvalidRequest("request could not be encoded"))?;
        if bytes.len() > MAX_FRAME {
            return Err(LatchrunError::FrameTooLarge);
        }
        bytes.push(b'\n');
        Ok(bytes)
    }
}

/// A reply with command output and server-authored messages removed.
pub enum Reply {
    Ok(serde_json::Value),
    Error(String),
    Accepted(String),
    Output,
    Finished(i32),
}

#[derive(Deserialize)]
struct Tag {
    #[serde(rename = "type")]
    kind: String,
}
#[derive(Deserialize)]
struct OkBody {
    data: serde_json::Value,
}
#[derive(Deserialize)]
struct ErrorBody {
    code: String,
}
#[derive(Deserialize)]
struct AcceptedBody {
    operation: String,
}
#[derive(Deserialize)]
struct FinishedBody {
    exit_code: i32,
}

fn body<T: DeserializeOwned>(frame: &[u8]) -> Result<T, LatchrunError> {
    // serde errors can quote the payload, so they are deliberately dropped.
    serde_json::from_slice(frame).map_err(|_| LatchrunError::Protocol("malformed message"))
}

fn decode(frame: &[u8]) -> Result<Reply, LatchrunError> {
    Ok(match body::<Tag>(frame)?.kind.as_str() {
        "ok" => Reply::Ok(body::<OkBody>(frame)?.data),
        "error" => Reply::Error(safe_code(&body::<ErrorBody>(frame)?.code)),
        "accepted" => Reply::Accepted(body::<AcceptedBody>(frame)?.operation),
        // Reordered output frames end up here; their payload is never deserialized.
        "output" => Reply::Output,
        "finished" => Reply::Finished(body::<FinishedBody>(frame)?.exit_code),
        _ => return Err(LatchrunError::Protocol("unknown message type")),
    })
}

/// Pass through only strings shaped like Latchrun's error codes.
fn safe_code(code: &str) -> String {
    let plausible = !code.is_empty()
        && code.len() <= 64
        && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    if plausible { code } else { "unrecognized" }.to_owned()
}

/// Bounds every read by one overall deadline, so a trickling peer cannot extend it.
struct DeadlineStream {
    stream: UnixStream,
    deadline: Instant,
}

impl Read for DeadlineStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let remaining = self
            .deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or(io::ErrorKind::TimedOut)?;
        self.stream.set_read_timeout(Some(remaining))?;
        self.stream.read(buffer)
    }
}

fn deadline_after(timeout: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(timeout).unwrap_or(now)
}

pub struct FrameReader {
    reader: BufReader<DeadlineStream>,
    frame: Vec<u8>,
}

impl FrameReader {
    pub fn new(stream: UnixStream, timeout: Duration) -> Self {
        Self {
            reader: BufReader::new(DeadlineStream {
                stream,
                deadline: deadline_after(timeout),
            }),
            frame: Vec::new(),
        }
    }

    /// Replace the deadline for all following reads.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.reader.get_mut().deadline = deadline_after(timeout);
    }

    /// Read one reply. Output payloads are counted against the frame limit and
    /// skipped without being collected.
    pub fn next_reply(&mut self) -> Result<Reply, LatchrunError> {
        self.frame.clear();
        let mut length = 0_usize;
        let mut discarding = false;
        loop {
            let available = match self.reader.fill_buf() {
                Ok(available) => available,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(read_error(error.kind())),
            };
            if available.is_empty() {
                return Err(LatchrunError::Disconnected);
            }
            let mut used = 0_usize;
            let mut complete = false;
            for &byte in available {
                used = used.saturating_add(1);
                if byte == b'\n' {
                    complete = true;
                    break;
                }
                if length >= MAX_FRAME {
                    return Err(LatchrunError::FrameTooLarge);
                }
                length = length.saturating_add(1);
                if !discarding {
                    self.frame.push(byte);
                    if self.frame == OUTPUT_PREFIX {
                        discarding = true;
                        self.frame.clear();
                    }
                }
            }
            self.reader.consume(used);
            if complete {
                return if discarding {
                    Ok(Reply::Output)
                } else {
                    decode(&self.frame)
                };
            }
        }
    }
}

const fn read_error(kind: io::ErrorKind) -> LatchrunError {
    match kind {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => LatchrunError::Timeout,
        io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe => LatchrunError::Disconnected,
        other => LatchrunError::Io(other),
    }
}

/// Latchrun's identifier rule for sessions and operations.
pub fn validate_id(value: &str) -> Result<(), LatchrunError> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(LatchrunError::InvalidRequest(
            "identifiers must be 1-64 ASCII letters, digits, underscores or hyphens",
        ));
    }
    Ok(())
}

pub fn validate_submission(request: &SubmitExactRequest) -> Result<(), LatchrunError> {
    validate_id(&request.session)?;
    validate_id(&request.operation_id)?;
    if request.argv.is_empty() {
        return Err(LatchrunError::InvalidRequest("argv must not be empty"));
    }
    Ok(())
}
