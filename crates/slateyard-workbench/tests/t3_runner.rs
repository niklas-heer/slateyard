//! End-to-end tests of the T3 Code runner against a fake `t3` executable.
//!
//! The fake records every call and its standard input in a state directory and answers like
//! `t3 v0.1.14`. Files in that directory switch its behavior: `status` and `error` shape the
//! `thread show` reply, `missing` makes the thread unknown, `broken` makes the server
//! unreachable, `project-exists` makes `project add` report an existing project, and
//! `start-output` replaces the `thread start` reply.

#[cfg(test)]
mod t3 {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::thread;
    use std::time::Duration;

    use slateyard_model::{
        AttemptId, IdSource, RunnerKind, RunnerOptions, SessionHandle, SessionState,
        SystemIdSource, ThreadNumber,
    };
    use slateyard_workbench::{
        SessionBackend, SessionStartSpec, T3_STOP_NOTICE, T3Backend, TmuxBackend, WorkbenchError,
    };
    use tempfile::TempDir;

    const FAKE_T3: &str = r#"#!/bin/sh
state='@STATE@'
last=''
for arg in "$@"; do last=$arg; done
printf '%s\n' "$*" >> "$state/calls"
if [ "$1" = "--version" ]; then
    echo "t3 v0.1.14-fake"
    exit 0
fi
case "$1 $2" in
"project add")
    printf '%s\n' "$@" > "$state/project-args"
    if [ -e "$state/project-exists" ]; then
        echo "[21:14:25.722] ERROR (#2): ProjectAlreadyExistsError: An active project already exists for '$last'." >&2
        echo "    at projectAddMutation (file:///app.mjs:1:1)" >&2
        exit 1
    fi
    echo '{"projectId":"p-1"}'
    ;;
"thread start")
    printf '%s\n' "$@" > "$state/start-args"
    cat > "$state/start-prompt"
    if [ -e "$state/start-output" ]; then
        cat "$state/start-output"
    else
        echo '{"thread":{"threadId":"thread-1","link":"https://app.t3.codes/threads/env/thread-1"}}'
    fi
    ;;
"thread show")
    printf '%s\n' "$@" > "$state/show-args"
    if [ -e "$state/missing" ]; then
        echo "Thread $last is no longer available." >&2
        exit 1
    fi
    if [ -e "$state/broken" ]; then
        echo "connect ECONNREFUSED: the T3 Code server is unreachable" >&2
        exit 2
    fi
    status=$(cat "$state/status" 2>/dev/null || echo running)
    error=$(cat "$state/error" 2>/dev/null || echo null)
    printf '{"thread":{"threadId":"%s","title":"demo","link":"https://app.t3.codes/threads/env/%s","status":"%s","settled":false},"messages":[{"role":"user","runId":"r1","text":"Fix bug"},{"role":"assistant","runId":"r1","text":"Patched the parser.\\n\\nAll tests pass."}],"error":%s}\n' "$last" "$last" "$status" "$error"
    ;;
"thread send")
    printf '%s\n' "$@" > "$state/send-args"
    if [ -e "$state/missing" ]; then
        echo "Thread is no longer available." >&2
        exit 1
    fi
    cat >> "$state/sent"
    printf '\n--\n' >> "$state/sent"
    echo '{"queued":true}'
    ;;
*)
    echo "unexpected call: $*" >&2
    exit 64
    ;;
esac
"#;

    /// A fake `t3` program and its state directory.
    struct FakeT3 {
        dir: TempDir,
        program: PathBuf,
    }

    impl FakeT3 {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let state = dir.path().join("state");
            fs::create_dir(&state).unwrap();
            let program = dir.path().join("t3");
            let script = FAKE_T3.replace("@STATE@", state.to_str().unwrap());
            fs::write(&program, script).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
            let fake = Self { dir, program };
            fake.warm_up();
            fake
        }

        /// Another test thread can fork while this one briefly holds the script's write
        /// handle, and exec then fails with ETXTBSY. Retry until the script runs once.
        fn warm_up(&self) {
            for _ in 0..50 {
                match self.backend().check_available() {
                    Ok(_) => {
                        fs::remove_file(self.state("calls")).unwrap();
                        return;
                    }
                    Err(WorkbenchError::Spawn { source, .. })
                        if source.raw_os_error() == Some(26) =>
                    {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(error) => panic!("fake t3 does not run: {error}"),
                }
            }
            panic!("fake t3 stayed busy");
        }

        fn backend(&self) -> T3Backend {
            T3Backend::new().with_program(&self.program)
        }

        fn state(&self, name: &str) -> PathBuf {
            self.dir.path().join("state").join(name)
        }

        fn set(&self, name: &str, content: &str) {
            fs::write(self.state(name), content).unwrap();
        }

        fn read(&self, name: &str) -> String {
            fs::read_to_string(self.state(name)).unwrap_or_default()
        }

        fn lines(&self, name: &str) -> Vec<String> {
            self.read(name).lines().map(str::to_owned).collect()
        }

        fn workdir(&self) -> PathBuf {
            let path = self.dir.path().join("work tree");
            fs::create_dir_all(&path).unwrap();
            path
        }
    }

    fn spec(working_dir: &Path, command: &[&str]) -> SessionStartSpec {
        SessionStartSpec {
            board_name: "demo".to_owned(),
            thread_number: ThreadNumber::new(7).unwrap(),
            attempt_id: AttemptId::new(SystemIdSource.next_ulid()).unwrap(),
            actor: "claude-1".to_owned(),
            working_dir: working_dir.to_path_buf(),
            proof_path: working_dir.join(".slateyard-proof.json"),
            socket_path: Some(PathBuf::from("/run/slateyard/daemon.sock")),
            command: command.iter().map(|arg| (*arg).to_owned()).collect(),
            runner_options: RunnerOptions::default(),
            thread_title: Some("Fix the parser".to_owned()),
        }
    }

    fn handle(thread_id: &str) -> SessionHandle {
        SessionHandle {
            kind: RunnerKind::T3,
            attempt_id: AttemptId::new(SystemIdSource.next_ulid()).unwrap(),
            session_id: thread_id.to_owned(),
            pane_id: None,
            link: None,
        }
    }

    #[test]
    fn start_registers_the_project_and_starts_a_thread_with_slateyard_context() {
        let fake = FakeT3::new();
        let backend = fake.backend().with_base_dir("/data/t3 home");
        let workdir = fake.workdir();
        let mut spec = spec(&workdir, &["Fix", "bug"]);
        spec.runner_options = RunnerOptions {
            provider: Some("claudeAgent".to_owned()),
            model: Some("claude-opus-5-5".to_owned()),
            options: vec!["effort=high".to_owned()],
        };

        let session = backend.start(&spec).unwrap().unwrap();
        assert_eq!(backend.kind(), RunnerKind::T3);
        assert_eq!(session.kind, RunnerKind::T3);
        assert_eq!(session.session_id, "thread-1");
        assert_eq!(session.attempt_id, spec.attempt_id);
        assert_eq!(session.pane_id, None);
        assert_eq!(
            session.link.as_deref(),
            Some("https://app.t3.codes/threads/env/thread-1")
        );

        let workdir_text = workdir.to_str().unwrap();
        assert_eq!(
            fake.lines("project-args"),
            [
                "project",
                "add",
                "--base-dir",
                "/data/t3 home",
                "--title",
                "slateyard:demo#7",
                workdir_text,
            ]
        );
        assert_eq!(
            fake.lines("start-args"),
            [
                "thread",
                "start",
                "--base-dir",
                "/data/t3 home",
                "--title",
                "demo#7: Fix the parser",
                "--provider",
                "claudeAgent",
                "--model",
                "claude-opus-5-5",
                "--option",
                "effort=high",
                "--json",
                workdir_text,
                "-",
            ]
        );
        let prompt = fake.read("start-prompt");
        assert!(prompt.starts_with("Fix bug\n"), "{prompt}");
        for expected in [
            "- Board: demo",
            "- Thread: #7 Fix the parser",
            &format!("- Worktree: {workdir_text}"),
            "- SLATEYARD_SOCKET: /run/slateyard/daemon.sock",
            "SLATEYARD_PROOF_PATH: ",
            "SLATEYARD_AGENT=claude-1",
            "slateyard post 7 result",
            "slateyard release 7 --done",
        ] {
            assert!(
                prompt.contains(expected),
                "missing {expected:?} in:\n{prompt}"
            );
        }
        // The path with a space is quoted for the export line.
        assert!(prompt.contains(&format!(
            "SLATEYARD_PROOF_PATH='{workdir_text}/.slateyard-proof.json'"
        )));
    }

    #[test]
    fn start_tolerates_an_existing_project_and_defaults_the_request() {
        let fake = FakeT3::new();
        fake.set("project-exists", "");
        fake.set("start-output", "thread-77\n");
        let backend = fake.backend();
        let session = backend.start(&spec(&fake.workdir(), &[])).unwrap().unwrap();
        assert_eq!(session.session_id, "thread-77");
        // The link comes from a follow-up `thread show`.
        assert_eq!(
            session.link.as_deref(),
            Some("https://app.t3.codes/threads/env/thread-77")
        );
        assert!(
            fake.read("start-prompt")
                .starts_with("Work on Slateyard thread #7: Fix the parser\n")
        );
        // No provider or model flags unless asked for.
        assert!(!fake.lines("start-args").contains(&"--provider".to_owned()));
    }

    #[test]
    fn start_rejects_bad_input_before_calling_t3() {
        let fake = FakeT3::new();
        let backend = fake.backend();
        let missing = fake.dir.path().join("nope");
        assert!(matches!(
            backend.start(&spec(&missing, &[])),
            Err(WorkbenchError::InvalidInput(_))
        ));
        let mut options_only = spec(&fake.workdir(), &[]);
        options_only.runner_options.options = vec!["effort=high".to_owned()];
        assert!(matches!(
            backend.start(&options_only),
            Err(WorkbenchError::InvalidInput(_))
        ));
        assert_eq!(fake.read("calls"), "");

        // A reply without a thread id is an error, not a session.
        fake.set("start-output", r#"{"ok":true}"#);
        let error = backend.start(&spec(&fake.workdir(), &[])).unwrap_err();
        assert!(matches!(error, WorkbenchError::T3 { .. }), "{error}");
    }

    #[test]
    fn observe_maps_thread_status_onto_session_state() {
        let fake = FakeT3::new();
        let backend = fake.backend();
        let session = handle("thread-1");

        assert_eq!(backend.observe(&session), SessionState::Alive);
        assert_eq!(
            fake.lines("show-args"),
            ["thread", "show", "--messages", "0", "--json", "thread-1"]
        );

        fake.set("status", "idle");
        assert_eq!(
            backend.observe(&session),
            SessionState::Exited { code: Some(0) }
        );
        fake.set("status", "completed");
        fake.set("error", r#""the provider crashed""#);
        assert_eq!(
            backend.observe(&session),
            SessionState::Exited { code: Some(1) }
        );
        fs::remove_file(fake.state("error")).unwrap();
        fake.set("status", "failed");
        assert_eq!(
            backend.observe(&session),
            SessionState::Exited { code: Some(1) }
        );

        fake.set("broken", "");
        let SessionState::Unknown { reason } = backend.observe(&session) else {
            panic!("an unreachable server is ambiguous");
        };
        assert!(reason.contains("unreachable"), "{reason}");
        fs::remove_file(fake.state("broken")).unwrap();

        fake.set("missing", "");
        assert_eq!(backend.observe(&session), SessionState::Missing);
    }

    #[test]
    fn observe_never_runs_t3_for_foreign_or_unsafe_handles() {
        let fake = FakeT3::new();
        let backend = fake.backend();
        let mut tmux = handle("sy-demo-7");
        tmux.kind = RunnerKind::Tmux;
        assert!(matches!(
            backend.observe(&tmux),
            SessionState::Unknown { .. }
        ));
        assert!(matches!(
            backend.observe(&handle("--help")),
            SessionState::Unknown { .. }
        ));
        assert!(matches!(
            backend.send_message(&handle("a b"), "hi"),
            Err(WorkbenchError::InvalidInput(_))
        ));
        assert_eq!(fake.read("calls"), "");
    }

    #[test]
    fn preview_shows_the_latest_messages() {
        let fake = FakeT3::new();
        let backend = fake.backend();
        let session = handle("thread-1");
        assert_eq!(
            backend.preview(&session, 8).unwrap(),
            "[user] Fix bug\n[assistant] Patched the parser.\nAll tests pass."
        );
        assert_eq!(
            fake.lines("show-args"),
            ["thread", "show", "--messages", "4", "--json", "thread-1"]
        );
        assert_eq!(backend.preview(&session, 1).unwrap(), "All tests pass.");
        fake.set("status", "idle");
        assert_eq!(
            backend.observe_with_preview(&session, 2),
            (
                SessionState::Exited { code: Some(0) },
                Some("[assistant] Patched the parser.\nAll tests pass.".to_owned())
            )
        );
        fake.set("missing", "");
        assert!(matches!(
            backend.preview(&session, 8),
            Err(WorkbenchError::T3ThreadMissing { .. })
        ));
    }

    #[test]
    fn attach_command_shows_the_thread() {
        let fake = FakeT3::new();
        let backend = fake.backend().with_base_dir("/data/t3");
        let attach = backend.attach_command(&handle("thread-1")).unwrap();
        assert_eq!(attach.program, fake.program.to_str().unwrap());
        assert_eq!(
            attach.args,
            [
                "thread",
                "show",
                "--base-dir",
                "/data/t3",
                "--messages",
                "20",
                "thread-1"
            ]
        );
    }

    #[test]
    fn send_message_queues_text_on_stdin() {
        let fake = FakeT3::new();
        let backend = fake.backend();
        let message = "--not-a-flag\nsecond line";
        backend.send_message(&handle("thread-1"), message).unwrap();
        assert_eq!(
            fake.lines("send-args"),
            ["thread", "send", "--json", "thread-1", "-"]
        );
        assert_eq!(fake.read("sent"), format!("{message}\n--\n"));

        assert!(matches!(
            backend.send_message(&handle("thread-1"), "  "),
            Err(WorkbenchError::InvalidInput(_))
        ));
        fake.set("missing", "");
        let error = backend
            .send_message(&handle("thread-1"), "hello")
            .unwrap_err();
        assert!(matches!(error, WorkbenchError::T3ThreadMissing { .. }));
        assert_eq!(error.code(), slateyard_model::ErrorCode::NotFound);
    }

    #[test]
    fn request_stop_sends_the_lease_notice_and_ignores_missing_threads() {
        let fake = FakeT3::new();
        let backend = fake.backend();
        backend.request_stop(&handle("thread-1")).unwrap();
        assert_eq!(fake.read("sent"), format!("{T3_STOP_NOTICE}\n--\n"));
        fake.set("missing", "");
        backend.request_stop(&handle("thread-1")).unwrap();
    }

    #[test]
    fn request_stop_skips_settled_and_missing_threads() {
        let fake = FakeT3::new();
        let backend = fake.backend();
        fake.set("status", "idle");
        backend.request_stop(&handle("thread-1")).unwrap();
        fake.set("status", "cancelled");
        backend.request_stop(&handle("thread-1")).unwrap();
        fs::remove_file(fake.state("status")).unwrap();
        fake.set("missing", "");
        backend.request_stop(&handle("thread-1")).unwrap();
        assert!(
            !fake.read("calls").contains("thread send"),
            "a settled or missing thread must not be woken: {}",
            fake.read("calls")
        );
        assert_eq!(fake.read("sent"), "");

        fs::remove_file(fake.state("missing")).unwrap();
        fake.set("status", "running");
        backend.request_stop(&handle("thread-1")).unwrap();
        assert_eq!(fake.read("sent"), format!("{T3_STOP_NOTICE}\n--\n"));
    }

    #[test]
    fn check_available_reports_the_version_or_a_spawn_error() {
        let fake = FakeT3::new();
        assert_eq!(fake.backend().check_available().unwrap(), "t3 v0.1.14-fake");
        let absent = T3Backend::new().with_program(fake.dir.path().join("no-such-t3"));
        let error = absent.check_available().unwrap_err();
        assert!(matches!(error, WorkbenchError::Spawn { .. }), "{error}");
        assert_eq!(error.code(), slateyard_model::ErrorCode::Unavailable);
    }

    #[test]
    fn tmux_cannot_be_steered_with_messages() {
        let tmux = TmuxBackend::with_socket_name("unused");
        let mut session = handle("sy-demo-7");
        session.kind = RunnerKind::Tmux;
        assert!(matches!(
            tmux.send_message(&session, "hello"),
            Err(WorkbenchError::Unsupported {
                runner: RunnerKind::Tmux,
                operation: "send"
            })
        ));
    }
}
