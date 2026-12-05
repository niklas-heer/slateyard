//! Round trips against a mock daemon listening on a real Unix socket.

#![allow(
    clippy::expect_used,
    reason = "mock daemon helpers outside #[test] functions should fail loudly"
)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use slateyard_api::{
    ApiError, PROTOCOL_VERSION, Request, RequestEnvelope, Response, ResponseEnvelope,
};
use slateyard_client::{ClientError, MAX_RESPONSE_BYTES, SlateyardClient, WaitParams};
use slateyard_model::{ErrorCode, EventSeq, InstanceId, RequestId};
use tempfile::TempDir;

struct Mock {
    _dir: TempDir,
    socket: PathBuf,
    server: JoinHandle<Vec<RequestEnvelope>>,
}

impl Mock {
    /// Serve one connection per reply, writing each reply verbatim.
    fn raw(replies: Vec<Vec<u8>>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("d.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let server = thread::spawn(move || serve(&listener, replies));
        Self {
            _dir: dir,
            socket,
            server,
        }
    }

    fn envelopes(replies: &[ResponseEnvelope]) -> Self {
        Self::raw(replies.iter().map(line).collect())
    }

    fn client(&self) -> SlateyardClient {
        SlateyardClient::new(&self.socket).with_timeout(Duration::from_secs(10))
    }

    fn requests(self) -> Vec<RequestEnvelope> {
        self.server.join().expect("mock server")
    }
}

fn serve(listener: &UnixListener, replies: Vec<Vec<u8>>) -> Vec<RequestEnvelope> {
    replies
        .into_iter()
        .map(|reply| {
            let (stream, _) = listener.accept().expect("accept");
            let mut request = String::new();
            BufReader::new(&stream)
                .read_line(&mut request)
                .expect("read request");
            // The client may hang up early, for example on an oversized frame.
            let _ = (&stream).write_all(&reply);
            serde_json::from_str(&request).expect("request envelope")
        })
        .collect()
}

fn line(envelope: &ResponseEnvelope) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(envelope).expect("encode");
    bytes.push(b'\n');
    bytes
}

fn pong() -> ResponseEnvelope {
    ResponseEnvelope::ok(Response::Pong {
        instance_id: InstanceId::new("instance").expect("id"),
        cursor: EventSeq::new(7),
    })
}

#[test]
fn successful_round_trip_sends_a_versioned_envelope() {
    let mock = Mock::envelopes(&[pong()]);
    let client = mock
        .client()
        .with_actor(Some("claude-1".to_owned()))
        .with_request_id(Some(RequestId::new("req-1").expect("id")));
    let reply = client.ping().expect("ping");
    assert_eq!(reply.cursor, EventSeq::new(7));

    let requests = mock.requests();
    assert_eq!(requests[0].version, PROTOCOL_VERSION);
    assert_eq!(requests[0].actor.as_deref(), Some("claude-1"));
    assert_eq!(requests[0].request, Request::Ping);
    assert_eq!(requests[0].request_id, None, "reads never consume the key");
}

#[test]
fn mutations_carry_the_request_id() {
    let mock = Mock::envelopes(&[ResponseEnvelope::ok(Response::ShuttingDown)]);
    mock.client()
        .with_request_id(Some(RequestId::new("req-1").expect("id")))
        .shutdown()
        .expect("shutdown");
    let requests = mock.requests();
    assert_eq!(
        requests[0].request_id,
        Some(RequestId::new("req-1").expect("id"))
    );
}

#[test]
fn structured_api_errors_are_preserved() {
    let error = ApiError::new(ErrorCode::LeaseHeld, "thread 42 is held")
        .with_details(serde_json::json!({"actor": "codex-2"}));
    let mock = Mock::envelopes(&[ResponseEnvelope::err(error.clone())]);
    let failure = mock.client().ping().expect_err("must fail");
    assert_eq!(failure.code(), ErrorCode::LeaseHeld);
    assert_eq!(failure.api_error(), Some(&error));
    assert_eq!(failure.to_api_error(), error);
    mock.requests();
}

#[test]
fn protocol_mismatch_is_reported_before_parsing() {
    let mock = Mock::raw(vec![b"{\"version\":99,\"shape\":\"unknown\"}\n".to_vec()]);
    let failure = mock.client().ping().expect_err("must fail");
    assert!(
        matches!(failure, ClientError::ProtocolVersion { found: 99, .. }),
        "{failure}"
    );
    assert_eq!(failure.code(), ErrorCode::Unavailable);
    mock.requests();
}

#[test]
fn oversized_frames_are_rejected() {
    let mut reply = vec![b'x'; MAX_RESPONSE_BYTES + 1];
    reply.push(b'\n');
    let mock = Mock::raw(vec![reply]);
    let failure = mock.client().ping().expect_err("must fail");
    assert!(
        matches!(failure, ClientError::ResponseTooLarge(MAX_RESPONSE_BYTES)),
        "{failure}"
    );
    mock.requests();
}

#[test]
fn truncated_and_wrong_kind_responses_are_rejected() {
    let mock = Mock::raw(vec![
        b"{\"version\":1".to_vec(),
        line(&ResponseEnvelope::ok(Response::ShuttingDown)),
    ]);
    let client = mock.client();
    let truncated = client.ping().expect_err("truncated");
    assert!(matches!(truncated, ClientError::InvalidResponse(_)));
    let wrong = client.ping().expect_err("wrong kind");
    assert!(wrong.to_string().contains("shutting_down"), "{wrong}");
    mock.requests();
}

#[test]
fn silent_daemon_times_out() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("d.sock");
    let _listener = UnixListener::bind(&socket).expect("bind");
    let failure = SlateyardClient::new(&socket)
        .with_timeout(Duration::from_millis(50))
        .ping()
        .expect_err("must time out");
    assert!(
        matches!(failure, ClientError::ResponseTimeout(_)),
        "{failure}"
    );
    // A transport timeout is a timeout, so the CLI exits with code 4.
    assert_eq!(failure.code(), ErrorCode::Timeout);
    assert_eq!(failure.code().exit_code(), 4);
}

#[test]
fn wait_allows_the_requested_duration_plus_grace() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("d.sock");
    let listener = UnixListener::bind(&socket).expect("bind");
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        let mut request = String::new();
        BufReader::new(&stream)
            .read_line(&mut request)
            .expect("read");
        thread::sleep(Duration::from_millis(200));
        let reply = ResponseEnvelope::err(ApiError::new(ErrorCode::Timeout, "no event"));
        (&stream).write_all(&line(&reply)).expect("write");
    });
    let failure = SlateyardClient::new(&socket)
        .with_timeout(Duration::from_millis(100))
        .wait_event(WaitParams {
            timeout_ms: 2_000,
            ..WaitParams::default()
        })
        .expect_err("daemon timeout");
    assert_eq!(failure.code(), ErrorCode::Timeout);
    server.join().expect("server");
}

#[test]
fn missing_daemon_without_auto_start_is_unavailable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let failure = SlateyardClient::new(dir.path().join("absent.sock"))
        .ping()
        .expect_err("nothing listens");
    assert!(matches!(failure, ClientError::Connect { .. }), "{failure}");
    assert_eq!(failure.code(), ErrorCode::Unavailable);
}

#[test]
fn auto_start_reports_a_missing_daemon_binary() {
    let dir = tempfile::tempdir().expect("tempdir");
    let failure = SlateyardClient::with_auto_start(dir.path().join("absent.sock"), true)
        .with_daemon_program(dir.path().join("no-such-daemon"))
        .ping()
        .expect_err("cannot spawn");
    assert!(matches!(failure, ClientError::AutoStart(_)), "{failure}");
}

#[test]
fn auto_start_polls_until_the_socket_accepts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("d.sock");
    let late = socket.clone();
    // `true` stands in for the daemon binary; the listener appears shortly afterwards.
    let server = thread::spawn(move || {
        thread::sleep(Duration::from_millis(150));
        let listener = UnixListener::bind(&late).expect("bind");
        serve(&listener, vec![line(&pong())])
    });
    SlateyardClient::with_auto_start(&socket, true)
        .with_daemon_program("true")
        .ping()
        .expect("ping after start");
    server.join().expect("server");
}
