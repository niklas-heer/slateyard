//! Behavior tests against a scripted Unix-socket server that speaks Latchrun's protocol.

use std::{
    fs,
    io::{self, BufRead, BufReader, Write},
    os::unix::{
        fs::{PermissionsExt, symlink},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use slateyard_latchrun::{
    LatchrunAlias, LatchrunClient, LatchrunError, LatchrunExecOutcome, LatchrunSessionSummary,
    MAX_FRAME, MockLatchrunClient, MockSubmit, OperationStatus, SubmitExactRequest, Timeouts,
    UnixLatchrunClient, resolve_runtime_dir, validate_worktree_binding,
};
use slateyard_model::ErrorCode;
use tempfile::TempDir;

const SECRET: &str = "sk-fake-DO-NOT-LEAK-7f3a9c";

fn private_dir() -> io::Result<TempDir> {
    // Latchrun limits runtime paths to 80 bytes, so avoid a long TMPDIR.
    let dir = tempfile::Builder::new()
        .prefix("sy-lr-")
        .tempdir_in("/tmp")?;
    set_mode(dir.path(), 0o700)?;
    Ok(dir)
}

fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

fn bind(runtime: &Path, mode: u32) -> io::Result<UnixListener> {
    let socket = runtime.join("service.sock");
    let listener = UnixListener::bind(&socket)?;
    set_mode(&socket, mode)?;
    Ok(listener)
}

struct Server {
    dir: TempDir,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Server {
    /// Serve every connection with `respond`; returning closes the connection.
    fn start<F>(respond: F) -> io::Result<Self>
    where
        F: Fn(&Value, &mut UnixStream) -> io::Result<()> + Send + 'static,
    {
        let dir = private_dir()?;
        let listener = bind(dir.path(), 0o600)?;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut line = String::new();
                if stream
                    .try_clone()
                    .and_then(|clone| BufReader::new(clone).read_line(&mut line))
                    .is_err()
                {
                    continue;
                }
                let Ok(request) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                seen.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(request.clone());
                // The client may hang up first; that is part of some tests.
                let _ = respond(&request, &mut stream);
            }
        });
        Ok(Self { dir, requests })
    }

    /// Reply to every request with these raw lines.
    fn replying(lines: Vec<String>) -> io::Result<Self> {
        Self::start(move |_, stream| {
            for line in &lines {
                send_line(stream, line)?;
            }
            Ok(())
        })
    }

    fn client(&self) -> UnixLatchrunClient {
        UnixLatchrunClient::new(self.dir.path()).with_timeouts(Timeouts {
            request: Duration::from_secs(5),
            run: Duration::from_secs(10),
        })
    }

    fn requests(&self) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn send_line(stream: &mut UnixStream, line: &str) -> io::Result<()> {
    stream.write_all(line.as_bytes())?;
    stream.write_all(b"\n")
}

fn accepted() -> String {
    r#"{"type":"accepted","operation":"op-1"}"#.to_owned()
}

fn finished(code: i32) -> String {
    format!(r#"{{"type":"finished","exit_code":{code}}}"#)
}

fn error(code: &str, message: &str) -> String {
    json!({"type":"error","code":code,"message":message}).to_string()
}

fn secret_bytes(repeat: usize) -> String {
    let bytes: Vec<u8> = SECRET
        .bytes()
        .cycle()
        .take(SECRET.len().saturating_mul(repeat))
        .collect();
    serde_json::to_string(&bytes).unwrap_or_default()
}

/// Field order as Latchrun serializes it.
fn output(repeat: usize) -> String {
    format!(
        r#"{{"type":"output","stream":"stdout","data":{}}}"#,
        secret_bytes(repeat)
    )
}

fn request() -> SubmitExactRequest {
    SubmitExactRequest {
        session: "work".to_owned(),
        operation_id: "op-1".to_owned(),
        argv: vec!["/bin/echo".to_owned(), "approved".to_owned()],
        working_dir: None,
    }
}

fn assert_secret_free(text: &str) {
    assert!(!text.contains(SECRET), "leaked secret: {text}");
    assert!(!text.contains("DO-NOT-LEAK"), "leaked secret: {text}");
    // The start of "sk-fake" as the byte array used on the wire.
    assert!(!text.contains("115,107,45"), "leaked bytes: {text}");
}

fn submit(lines: Vec<String>) -> Result<LatchrunExecOutcome, Box<dyn std::error::Error>> {
    let server = Server::replying(lines)?;
    Ok(server.client().submit_exact(&request())?)
}

/// Neither the debug nor the serialized form of an outcome may carry output.
fn secret_free(outcome: LatchrunExecOutcome) -> LatchrunExecOutcome {
    assert_secret_free(&format!("{outcome:?}"));
    assert_secret_free(&serde_json::to_string(&outcome).unwrap_or_default());
    outcome
}

fn session_view(id: &str, name: &str, operations: &Value) -> Value {
    json!({"id":id,"name":name,"status":"active","created_at":100,"expires_at":3700,
        "operations":operations})
}

fn inspect_data(id: &str, name: &str) -> Value {
    json!({"session":session_view(id, name, &json!([])),"environment":[],
        "credential_cache":"memory","cache_ttl_seconds":900,"cache_expires_at":1000,
        "unattended":true,"command_scope":"any_args","values_available":false,
        "profile_loaded":true,"sandbox_enabled":false,"sandbox_keychain":false})
}

fn ok(data: &Value) -> String {
    json!({"type":"ok","data":data}).to_string()
}

fn metadata_server() -> io::Result<Server> {
    Server::start(|request, stream| {
        let reply = match request["type"].as_str() {
            Some("ping") => ok(&json!({"status":"running","version":"0.3.2"})),
            Some("status") => ok(&json!({"sessions":[
                session_view("a1", "work", &json!([])),
                session_view("gone", "pruned", &json!([])),
            ]})),
            Some("inspect") if request["session"] == "gone" || request["session"] == "nope" => {
                error("unknown_session", "Session not found.")
            }
            Some("inspect") => ok(&inspect_data("a1", "work")),
            _ => error("invalid_request", "Invalid request."),
        };
        send_line(stream, &reply)
    })
}

#[test]
fn ping_list_and_inspect() {
    let server = metadata_server().unwrap();
    let client = server.client();
    assert_eq!(client.ping().unwrap(), "0.3.2");

    let sessions = client.list_sessions().unwrap();
    assert_eq!(sessions.len(), 1, "a session pruned mid-list is skipped");
    let inspected = client.inspect_session("work").unwrap();
    assert_eq!(sessions, vec![inspected.clone()]);
    assert_eq!(inspected.name, "work");
    assert_eq!(inspected.state, "active");
    assert!(inspected.unattended);
    assert_eq!(inspected.command_scope, "any_args");
    assert_eq!(inspected.cache_expires_at.as_deref(), Some("1000"));
    assert_eq!(inspected.sandbox_state.as_deref(), Some("disabled"));
    assert_eq!(inspected.raw["credential_cache"], "memory");

    let missing = client.inspect_session("nope").unwrap_err();
    assert!(matches!(missing, LatchrunError::UnknownSession(_)));
    assert_eq!(missing.code(), ErrorCode::NotFound);

    assert_eq!(server.requests()[0], json!({"type":"ping"}));
    assert_eq!(
        server.requests()[1],
        json!({"type":"status","session":null})
    );
}

#[test]
fn run_request_matches_latchrun_wire_format() {
    let server = Server::replying(vec![accepted(), finished(3)]).unwrap();
    let outcome = server.client().submit_exact(&request()).unwrap();
    assert_eq!(
        outcome,
        LatchrunExecOutcome::Completed {
            operation_id: "op-1".to_owned(),
            exit_code: 3
        }
    );
    assert_eq!(
        server.requests(),
        vec![json!({"type":"run","session":"work","operation":"op-1",
            "argv":["/bin/echo","approved"],"input":"null","origin":"mcp"})]
    );
}

#[test]
fn large_secret_output_is_drained_and_never_exposed() {
    let mut lines = vec![accepted()];
    // One frame close to the limit, many ordinary ones, and one with reordered fields.
    let large = output(9_000);
    assert!(large.len() > MAX_FRAME / 2 && large.len() <= MAX_FRAME);
    lines.push(large);
    lines.extend(std::iter::repeat_with(|| output(300)).take(100));
    lines.push(format!(
        r#"{{"data":{},"stream":"stderr","type":"output"}}"#,
        secret_bytes(10)
    ));
    lines.push(finished(0));
    assert!(matches!(
        secret_free(submit(lines).unwrap()),
        LatchrunExecOutcome::Completed { exit_code: 0, .. }
    ));
}

#[test]
fn hostile_or_broken_replies_never_echo_payloads() {
    let oversized = output(20_000);
    assert!(oversized.len() > MAX_FRAME);
    for lines in [
        vec![accepted(), oversized],
        vec![accepted(), format!("{{garbage {SECRET}")],
        vec![accepted(), error(SECRET, SECRET)],
        vec![accepted(), error("provider_error", SECRET)],
        vec![accepted(), output(3), finished(999)],
        vec![accepted(), json!({"type":SECRET}).to_string()],
        vec![output(3), finished(0)],
        vec![finished(0)],
        vec![r#"{"type":"accepted","operation":"other"}"#.to_owned()],
    ] {
        assert!(matches!(
            secret_free(submit(lines).unwrap()),
            LatchrunExecOutcome::UnknownOutcome { .. }
        ));
    }
    assert!(matches!(
        secret_free(submit(vec![error("policy_denied", SECRET)]).unwrap()),
        LatchrunExecOutcome::PolicyDenied { .. }
    ));

    let server = Server::replying(vec![error(SECRET, SECRET)]).unwrap();
    let failure = server.client().ping().unwrap_err();
    assert_secret_free(&format!("{failure} {failure:?}"));
}

#[test]
fn refusals_map_to_distinct_outcomes() {
    let denied = |code: &str| secret_free(submit(vec![error(code, "static message")]).unwrap());
    match denied("policy_denied") {
        LatchrunExecOutcome::PolicyDenied {
            operation_id,
            reason,
        } => {
            assert_eq!(operation_id, "op-1");
            assert!(reason.starts_with("policy_denied"));
            assert!(!reason.contains("approved"), "no raw argv: {reason}");
        }
        other => panic!("unexpected {other:?}"),
    }
    assert!(matches!(
        secret_free(submit(vec![accepted(), error("policy_denied", "")]).unwrap()),
        LatchrunExecOutcome::PolicyDenied { .. }
    ));
    for code in ["session_inactive", "unknown_session"] {
        assert!(matches!(
            denied(code),
            LatchrunExecOutcome::InactiveSession { .. }
        ));
    }
    assert!(matches!(
        denied("duplicate_operation"),
        LatchrunExecOutcome::DuplicateOperation { .. }
    ));
    for code in ["service_stopping", "capacity"] {
        assert!(matches!(
            denied(code),
            LatchrunExecOutcome::ServiceUnavailable { .. }
        ));
    }
    assert!(matches!(
        denied("journal_unavailable"),
        LatchrunExecOutcome::UnknownOutcome { .. }
    ));
    let server = Server::replying(vec![error("invalid_request", "")]).unwrap();
    assert!(matches!(
        server.client().submit_exact(&request()),
        Err(LatchrunError::Service(_))
    ));
}

#[test]
fn disconnect_after_acceptance_is_unknown_then_reconciled() {
    let server = Server::start(|request, stream| match request["type"].as_str() {
        Some("run") => {
            send_line(stream, &accepted())?;
            send_line(stream, &output(5))?;
            stream.write_all(br#"{"type":"fini"#)
        }
        _ => send_line(
            stream,
            &ok(&session_view(
                "a1",
                "work",
                &json!([
                    {"id":"op-1","status":"succeeded","exit_code":0},
                    {"id":"op-2","status":"running","exit_code":null},
                    {"id":"op-3","status":"failed","exit_code":7},
                    {"id":"op-4","status":"failed","exit_code":null},
                    {"id":"op-5","status":"unknown","exit_code":null},
                    {"id":"op-6","status":"reserved","exit_code":null},
                ]),
            )),
        ),
    })
    .unwrap();
    let client = server.client();
    let outcome = client.submit_exact(&request()).unwrap();
    assert!(matches!(
        &outcome,
        LatchrunExecOutcome::UnknownOutcome { operation_id, .. } if operation_id == "op-1"
    ));
    assert_secret_free(&format!("{outcome:?}"));

    let status = |id| client.operation_status("work", id).unwrap();
    assert_eq!(status("op-1"), OperationStatus::Completed { exit_code: 0 });
    assert_eq!(status("op-2"), OperationStatus::InFlight);
    assert_eq!(status("op-3"), OperationStatus::Completed { exit_code: 7 });
    for id in ["op-4", "op-5", "missing"] {
        assert!(matches!(status(id), OperationStatus::Unknown { .. }));
    }
    assert_eq!(status("op-6"), OperationStatus::InFlight);
    assert_eq!(
        server.requests().last().unwrap(),
        &json!({"type":"status","session":"work"})
    );
}

#[test]
fn silent_service_times_out() {
    for send_accept in [false, true] {
        let server = Server::start(move |_, stream| {
            if send_accept {
                send_line(stream, &accepted())?;
            }
            thread::sleep(Duration::from_secs(2));
            Ok(())
        })
        .unwrap();
        let client = server.client().with_timeouts(Timeouts {
            request: Duration::from_millis(200),
            run: Duration::from_millis(300),
        });
        let started = Instant::now();
        let outcome = client.submit_exact(&request()).unwrap();
        assert!(matches!(
            outcome,
            LatchrunExecOutcome::UnknownOutcome { .. }
        ));
        assert!(started.elapsed() < Duration::from_millis(1800));
    }
}

#[test]
fn trickled_bytes_cannot_extend_the_deadline() {
    let server = Server::start(|_, stream| {
        for _ in 0..100 {
            stream.write_all(b" ")?;
            thread::sleep(Duration::from_millis(30));
        }
        Ok(())
    })
    .unwrap();
    let client = server.client().with_timeouts(Timeouts {
        request: Duration::from_millis(250),
        run: Duration::from_secs(1),
    });
    let started = Instant::now();
    assert!(matches!(client.ping(), Err(LatchrunError::Timeout)));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn invalid_submissions_are_rejected_before_connecting() {
    let server = Server::replying(vec![]).unwrap();
    let client = server.client();
    let with = |change: fn(&mut SubmitExactRequest)| {
        let mut changed = request();
        change(&mut changed);
        client.submit_exact(&changed).unwrap_err()
    };
    assert!(matches!(
        with(|r| r.working_dir = Some(PathBuf::from("/tmp"))),
        LatchrunError::WorkingDirUnsupported
    ));
    assert!(matches!(
        with(|r| r.operation_id = "bad id".to_owned()),
        LatchrunError::InvalidRequest(_)
    ));
    assert!(matches!(
        with(|r| r.session = String::new()),
        LatchrunError::InvalidRequest(_)
    ));
    assert!(matches!(
        with(|r| r.argv.clear()),
        LatchrunError::InvalidRequest(_)
    ));
    assert!(matches!(
        with(|r| r.argv.push("x".repeat(MAX_FRAME))),
        LatchrunError::FrameTooLarge
    ));
    assert!(server.requests().is_empty());
}

#[test]
fn missing_service_is_unavailable() {
    let dir = private_dir().unwrap();
    for runtime in [dir.path().to_path_buf(), dir.path().join("absent")] {
        let client = UnixLatchrunClient::new(runtime);
        let failure = client.ping().unwrap_err();
        assert_eq!(failure.code(), ErrorCode::Unavailable);
        assert!(matches!(
            client.submit_exact(&request()).unwrap(),
            LatchrunExecOutcome::ServiceUnavailable { .. }
        ));
        assert!(client.operation_status("work", "op-1").is_err());
    }
    // A stale socket file with nothing listening.
    drop(bind(dir.path(), 0o600).unwrap());
    assert!(matches!(
        UnixLatchrunClient::new(dir.path()).ping(),
        Err(LatchrunError::ServiceUnavailable(_))
    ));
}

#[test]
fn unsafe_sockets_and_directories_are_rejected() {
    let check = |runtime: &Path| {
        let client = UnixLatchrunClient::new(runtime);
        let failure = client.ping().unwrap_err();
        assert!(client.submit_exact(&request()).is_err());
        failure
    };

    let regular = private_dir().unwrap();
    let file = regular.path().join("service.sock");
    fs::write(&file, b"not a socket").unwrap();
    set_mode(&file, 0o600).unwrap();
    assert!(matches!(check(regular.path()), LatchrunError::UnsafeSocket));

    for mode in [0o620, 0o602, 0o660, 0o640, 0o604] {
        let dir = private_dir().unwrap();
        let _listener = bind(dir.path(), mode).unwrap();
        assert!(matches!(check(dir.path()), LatchrunError::UnsafeSocket));
    }

    let target = private_dir().unwrap();
    let _listener = bind(target.path(), 0o600).unwrap();
    let linked = private_dir().unwrap();
    symlink(
        target.path().join("service.sock"),
        linked.path().join("service.sock"),
    )
    .unwrap();
    assert!(matches!(check(linked.path()), LatchrunError::UnsafeSocket));

    let alias = linked.path().join("dir-link");
    symlink(target.path(), &alias).unwrap();
    assert!(matches!(check(&alias), LatchrunError::UnsafeRuntime));

    set_mode(target.path(), 0o750).unwrap();
    assert!(matches!(check(target.path()), LatchrunError::UnsafeRuntime));
    assert!(matches!(
        check(Path::new("relative")),
        LatchrunError::UnsafeRuntime
    ));
    let long = PathBuf::from(format!("/tmp/{}", "x".repeat(90)));
    assert!(matches!(check(&long), LatchrunError::UnsafeRuntime));
}

#[test]
fn runtime_directory_resolution_matches_latchrun() {
    assert_eq!(
        resolve_runtime_dir(None, 1000),
        PathBuf::from("/tmp/latchrun-1000")
    );
    assert_eq!(
        resolve_runtime_dir(Some("/run/custom".into()), 1000),
        PathBuf::from("/run/custom")
    );
}

#[test]
fn worktree_binding() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    let root = base.join("worktrees");
    let inside = root.join("attempt-1");
    let sibling = base.join("worktrees-evil");
    let repo = base.join("repo/.git");
    let other = base.join("other/.git");
    for path in [&inside, &sibling, &repo, &other] {
        fs::create_dir_all(path).unwrap();
    }
    symlink(&sibling, root.join("escape")).unwrap();
    let alias = LatchrunAlias {
        name: "deploy".to_owned(),
        session: "work".to_owned(),
        argv: request().argv,
        repo_common_dir: repo.to_str().map(str::to_owned),
        worktree_root_prefix: root.to_str().map(str::to_owned),
    };
    validate_worktree_binding(&alias, &inside, Some(&repo)).unwrap();
    validate_worktree_binding(&alias, &inside, Some(&repo.join("../.git"))).unwrap();

    for (working_dir, common) in [
        (sibling.clone(), Some(&repo)),
        (root.join("escape"), Some(&repo)),
        (inside.join("../../worktrees-evil"), Some(&repo)),
        (root.clone(), Some(&repo)),
        (root.join("missing"), Some(&repo)),
        (PathBuf::from("."), Some(&repo)),
        (inside.clone(), Some(&other)),
        (inside.clone(), None),
    ] {
        let failure = validate_worktree_binding(&alias, &working_dir, common.map(PathBuf::as_path))
            .unwrap_err();
        assert!(
            matches!(failure, LatchrunError::WorktreeBinding(_)),
            "{working_dir:?}"
        );
        assert_eq!(failure.code(), ErrorCode::InvalidInput);
    }

    let relative = LatchrunAlias {
        worktree_root_prefix: Some(String::new()),
        ..alias.clone()
    };
    assert!(validate_worktree_binding(&relative, &inside, Some(&repo)).is_err());

    let unbound = LatchrunAlias {
        repo_common_dir: None,
        worktree_root_prefix: None,
        ..alias
    };
    validate_worktree_binding(&unbound, &sibling, None).unwrap();
}

#[test]
fn mock_simulates_outcomes_and_reconciliation() {
    let mock = Arc::new(MockLatchrunClient::new());
    mock.add_session(LatchrunSessionSummary::active("work"));
    assert_eq!(mock.ping().unwrap(), "mock");
    assert_eq!(mock.list_sessions().unwrap().len(), 1);
    assert!(mock.inspect_session("nope").is_err());

    let numbered = |id: &str| SubmitExactRequest {
        operation_id: id.to_owned(),
        ..request()
    };
    let submit = |id: &str| mock.submit_exact(&numbered(id)).unwrap();

    assert!(matches!(
        submit("a"),
        LatchrunExecOutcome::Completed { exit_code: 0, .. }
    ));
    assert!(matches!(
        submit("a"),
        LatchrunExecOutcome::DuplicateOperation { .. }
    ));
    mock.push_submit(MockSubmit::PolicyDenied {
        reason: "no".to_owned(),
    });
    assert!(matches!(
        submit("b"),
        LatchrunExecOutcome::PolicyDenied { .. }
    ));
    mock.push_submit(MockSubmit::ServiceUnavailable {
        reason: "down".to_owned(),
    });
    assert!(matches!(
        submit("c"),
        LatchrunExecOutcome::ServiceUnavailable { .. }
    ));
    mock.push_submit(MockSubmit::LostReply {
        status: OperationStatus::InFlight,
    });
    assert!(matches!(
        submit("d"),
        LatchrunExecOutcome::UnknownOutcome { .. }
    ));
    assert_eq!(
        mock.operation_status("work", "d").unwrap(),
        OperationStatus::InFlight
    );
    mock.set_operation_status("work", "d", OperationStatus::Completed { exit_code: 2 });
    let from_thread = {
        let mock = Arc::clone(&mock);
        thread::spawn(move || mock.operation_status("work", "d").ok())
    };
    assert_eq!(
        from_thread.join().unwrap(),
        Some(OperationStatus::Completed { exit_code: 2 })
    );
    assert!(matches!(
        mock.operation_status("work", "b").unwrap(),
        OperationStatus::Unknown { .. }
    ));

    let ids: Vec<String> = mock
        .submissions()
        .into_iter()
        .map(|r| r.operation_id)
        .collect();
    assert_eq!(ids, ["a", "b", "d"]);

    let with_dir = SubmitExactRequest {
        working_dir: Some(PathBuf::from("/tmp")),
        ..numbered("e")
    };
    assert!(matches!(
        mock.submit_exact(&with_dir),
        Err(LatchrunError::WorkingDirUnsupported)
    ));
    mock.set_working_dir_supported(true);
    assert!(mock.submit_exact(&with_dir).is_ok());

    let mut stopped = LatchrunSessionSummary::active("work");
    stopped.state = "stopped".to_owned();
    mock.add_session(stopped);
    assert!(matches!(
        submit("f"),
        LatchrunExecOutcome::InactiveSession { .. }
    ));

    mock.set_available(false);
    assert!(mock.ping().is_err());
    assert!(mock.operation_status("work", "d").is_err());
    assert!(matches!(
        submit("g"),
        LatchrunExecOutcome::ServiceUnavailable { .. }
    ));
}

/// A real `latchrun service serve` process in a private runtime, killed when dropped.
struct LiveService {
    binary: std::ffi::OsString,
    runtime: TempDir,
    child: Option<std::process::Child>,
}

impl LiveService {
    fn start(binary: std::ffi::OsString) -> io::Result<Self> {
        let mut service = Self {
            binary,
            runtime: private_dir()?,
            child: None,
        };
        service.child = Some(service.command().args(["service", "serve"]).spawn()?);
        Ok(service)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.binary);
        command
            .env_remove("LATCHRUN_DATA_DIR")
            .arg("--runtime-dir")
            .arg(self.runtime.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    /// A client for this service, returned once it answers a ping.
    fn client(&self) -> Result<UnixLatchrunClient, LatchrunError> {
        let client = UnixLatchrunClient::new(self.runtime.path());
        let started = Instant::now();
        loop {
            match client.ping() {
                Ok(_) => return Ok(client),
                Err(error) if started.elapsed() > Duration::from_secs(10) => return Err(error),
                Err(_) => thread::sleep(Duration::from_millis(20)),
            }
        }
    }
}

impl Drop for LiveService {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Conformance against a real binary, using Latchrun's fake provider only:
/// `LATCHRUN_BIN=/path/to/latchrun cargo test -p slateyard-latchrun -- --ignored`
#[test]
#[ignore = "needs a real latchrun binary in LATCHRUN_BIN"]
fn live_latchrun_conformance() {
    let binary = std::env::var_os("LATCHRUN_BIN").expect("set LATCHRUN_BIN");
    let service = LiveService::start(binary).unwrap();
    let client = service.client().unwrap();
    let project = private_dir().unwrap();

    let profile = project.path().join("profile.json");
    let echo = fs::canonicalize("/bin/echo").unwrap();
    let fail = fs::canonicalize("/bin/false").unwrap();
    fs::write(
        &profile,
        json!({"project":project.path(),"purpose":"conformance","provider":"fake",
            "credentials":{"TOKEN":"fake://conformance"},
            "commands":[{"executable":echo,"args":[SECRET]},{"executable":fail}]})
        .to_string(),
    )
    .unwrap();
    let start = service
        .command()
        .args(["session", "start", "work", "--profile"])
        .arg(&profile)
        .status()
        .unwrap();
    assert!(start.success());

    let sessions = client.list_sessions().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].name, "work");
    assert_eq!(sessions[0].state, "active");
    assert_eq!(sessions[0].command_scope, "exact");

    let run = |id: &str, argv: &[&str]| {
        let outcome = client
            .submit_exact(&SubmitExactRequest {
                session: "work".to_owned(),
                operation_id: id.to_owned(),
                argv: argv.iter().map(|&a| a.to_owned()).collect(),
                working_dir: None,
            })
            .unwrap();
        assert_secret_free(&format!("{outcome:?}"));
        outcome
    };
    let echo = echo.to_str().unwrap();
    let fail = fail.to_str().unwrap();
    assert!(matches!(
        run("ok", &[echo, SECRET]),
        LatchrunExecOutcome::Completed { exit_code: 0, .. }
    ));
    assert!(matches!(
        run("ok", &[echo, SECRET]),
        LatchrunExecOutcome::DuplicateOperation { .. }
    ));
    assert!(matches!(
        run("bad", &[fail]),
        LatchrunExecOutcome::Completed { exit_code: 1, .. }
    ));
    assert!(matches!(
        run("denied", &[echo, "not-approved"]),
        LatchrunExecOutcome::PolicyDenied { .. }
    ));
    assert_eq!(
        client.operation_status("work", "ok").unwrap(),
        OperationStatus::Completed { exit_code: 0 }
    );
    assert_eq!(
        client.operation_status("work", "bad").unwrap(),
        OperationStatus::Completed { exit_code: 1 }
    );
    assert!(matches!(
        client.operation_status("work", "denied").unwrap(),
        OperationStatus::Unknown { .. }
    ));
    assert!(matches!(
        client.inspect_session("nope"),
        Err(LatchrunError::UnknownSession(_))
    ));
    assert!(
        service
            .command()
            .args(["session", "stop", "work"])
            .status()
            .unwrap()
            .success()
    );
    assert!(matches!(
        run("late", &[fail]),
        LatchrunExecOutcome::InactiveSession { .. }
    ));
}
