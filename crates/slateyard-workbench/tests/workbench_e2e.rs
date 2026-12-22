//! End-to-end tests against real `git` repositories and a real tmux server.

#[cfg(test)]
#[allow(
    clippy::literal_string_with_formatting_args,
    reason = "tmux `#{...}` formats are intentional literals"
)]
mod e2e {
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::thread;
    use std::time::{Duration, Instant};

    use slateyard_model::{
        AttemptId, BoardId, Epoch, IdSource, InstanceId, LeaseProof, RunnerKind, SessionHandle,
        SessionState, SystemIdSource, ThreadId, ThreadNumber,
    };
    use slateyard_workbench::{
        NoneBackend, SessionBackend, SessionStartSpec, TmuxBackend, WorkbenchError,
        WorktreeManager, WorktreeProvisionSpec, tmux_session_name,
    };
    use tempfile::TempDir;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    struct Fixture {
        _temp: TempDir,
        repo: PathBuf,
        manager: WorktreeManager,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let base = fs::canonicalize(temp.path()).unwrap();
            let repo = base.join("repo");
            fs::create_dir(&repo).unwrap();
            git(&repo, &["init", "--quiet", "--initial-branch=main"]);
            git(&repo, &["config", "user.name", "Slateyard Test"]);
            git(&repo, &["config", "user.email", "test@example.invalid"]);
            git(&repo, &["config", "commit.gpgsign", "false"]);
            git(&repo, &["config", "core.hooksPath", "/dev/null"]);
            fs::write(repo.join("README.md"), "hello\n").unwrap();
            git(&repo, &["add", "."]);
            git(&repo, &["commit", "--quiet", "-m", "initial"]);
            let manager = WorktreeManager::new(base.join("worktrees"));
            Self {
                _temp: temp,
                repo,
                manager,
            }
        }

        fn spec(&self) -> WorktreeProvisionSpec {
            let ids = SystemIdSource;
            let attempt_id = AttemptId::new(ids.next_ulid()).unwrap();
            let thread_number = ThreadNumber::new(42).unwrap();
            WorktreeProvisionSpec {
                repo_root: self.repo.clone(),
                git_common_dir: WorktreeManager::resolve_git_common_dir(&self.repo).unwrap(),
                board_name: "../My Board/x".to_owned(),
                thread_number,
                attempt_id: attempt_id.clone(),
                base_commit: WorktreeManager::resolve_head_commit(&self.repo).unwrap(),
                proof: LeaseProof {
                    instance_id: InstanceId::new(ids.next_ulid()).unwrap(),
                    board_id: BoardId::new(ids.next_ulid()).unwrap(),
                    thread_id: ThreadId::new(ids.next_ulid()).unwrap(),
                    thread_number,
                    attempt_id,
                    epoch: Epoch::new(1),
                    actor: "claude-1".to_owned(),
                    token: ids.next_token(),
                },
            }
        }
    }

    #[test]
    fn consecutive_attempts_get_isolated_worktrees_with_proofs() {
        let fixture = Fixture::new();
        let first_spec = fixture.spec();
        let second_spec = fixture.spec();
        let first = fixture.manager.provision(&first_spec).unwrap();
        let second = fixture.manager.provision(&second_spec).unwrap();

        assert_ne!(first.path, second.path);
        assert_ne!(first.branch, second.branch);
        let root = fs::canonicalize(fixture.manager.worktrees_root()).unwrap();
        for (binding, spec) in [(&first, &first_spec), (&second, &second_spec)] {
            let path = Path::new(&binding.path);
            let leaf = format!("42-{}", spec.attempt_id);
            assert_eq!(path, root.join("---My-Board-x").join(&leaf));
            assert_eq!(binding.branch, format!("slateyard/{leaf}"));
            assert_eq!(binding.base_commit, spec.base_commit);
            assert_eq!(Path::new(&binding.git_common_dir), spec.git_common_dir);

            let proof_path = WorktreeManager::proof_path_for_worktree(path).unwrap();
            assert!(proof_path.starts_with(&spec.git_common_dir));
            let mode = fs::metadata(&proof_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            assert_eq!(
                WorktreeManager::read_proof(path).unwrap(),
                Some(spec.proof.clone())
            );

            let inspection = WorktreeManager::inspect_worktree(path).unwrap();
            assert!(inspection.exists);
            assert!(!inspection.is_dirty);
            assert_eq!(inspection.head_commit.as_ref(), Some(&spec.base_commit));
            assert_eq!(inspection.branch.as_ref(), Some(&binding.branch));
        }
        assert_eq!(WorktreeManager::read_proof(&fixture.repo).unwrap(), None);
        assert!(matches!(
            fixture.manager.provision(&first_spec),
            Err(WorkbenchError::WorktreeExists { .. })
        ));
    }

    #[test]
    fn cleanup_refuses_dirty_work_and_keeps_the_branch() {
        let fixture = Fixture::new();
        let binding = fixture.manager.provision(&fixture.spec()).unwrap();
        let path = Path::new(&binding.path);
        // Hiding untracked files in user configuration must not make work deletable.
        git(
            &fixture.repo,
            &["config", "status.showUntrackedFiles", "no"],
        );

        let scratch = path.join("scratch.txt");
        fs::write(&scratch, "unsaved").unwrap();
        assert!(WorktreeManager::inspect_worktree(path).unwrap().is_dirty);
        assert!(matches!(
            fixture.manager.remove_if_safe(path, &fixture.repo),
            Err(WorkbenchError::DirtyWorktree { .. })
        ));
        assert!(scratch.exists());
        fs::remove_file(&scratch).unwrap();

        fs::write(path.join("README.md"), "changed\n").unwrap();
        assert!(matches!(
            fixture.manager.remove_if_safe(path, &fixture.repo),
            Err(WorkbenchError::DirtyWorktree { .. })
        ));
        git(path, &["commit", "--quiet", "-am", "keep me"]);
        let tip = git(path, &["rev-parse", "HEAD"]);

        fixture.manager.remove_if_safe(path, &fixture.repo).unwrap();
        assert!(!WorktreeManager::inspect_worktree(path).unwrap().exists);
        assert_eq!(git(&fixture.repo, &["rev-parse", &binding.branch]), tip);
    }

    #[test]
    fn cleanup_refuses_paths_it_does_not_own_and_orphaned_commits() {
        let fixture = Fixture::new();
        let binding = fixture.manager.provision(&fixture.spec()).unwrap();
        let path = Path::new(&binding.path);
        let root = fixture.manager.worktrees_root().to_path_buf();

        for outside in [fixture.repo.clone(), root.clone()] {
            assert!(matches!(
                fixture.manager.remove_if_safe(&outside, &fixture.repo),
                Err(WorkbenchError::OutsideManagedRoot { .. })
            ));
        }
        let link = root.join("escape");
        std::os::unix::fs::symlink(&fixture.repo, &link).unwrap();
        assert!(matches!(
            fixture.manager.remove_if_safe(&link, &fixture.repo),
            Err(WorkbenchError::OutsideManagedRoot { .. })
        ));
        assert!(fixture.repo.join("README.md").exists());

        git(path, &["checkout", "--quiet", "--detach"]);
        git(
            path,
            &["commit", "--quiet", "--allow-empty", "-m", "orphan"],
        );
        assert!(matches!(
            fixture.manager.remove_if_safe(path, &fixture.repo),
            Err(WorkbenchError::UnpreservedCommits { .. })
        ));
        assert!(path.exists());
    }

    #[test]
    fn invalid_requests_create_nothing() {
        let fixture = Fixture::new();
        let mut bad_base = fixture.spec();
        bad_base.base_commit = "--detach".to_owned();
        assert!(matches!(
            fixture.manager.provision(&bad_base),
            Err(WorkbenchError::InvalidInput(_))
        ));
        let mut foreign_proof = fixture.spec();
        foreign_proof.proof = fixture.spec().proof;
        assert!(matches!(
            fixture.manager.provision(&foreign_proof),
            Err(WorkbenchError::InvalidInput(_))
        ));
        let other = Fixture::new();
        let mut wrong_repo = fixture.spec();
        wrong_repo.git_common_dir = other.spec().git_common_dir;
        assert!(matches!(
            fixture.manager.provision(&wrong_repo),
            Err(WorkbenchError::RepositoryMismatch { .. })
        ));
        assert!(!fixture.manager.worktrees_root().exists());

        let empty = tempfile::tempdir().unwrap();
        assert!(matches!(
            WorktreeManager::resolve_git_common_dir(empty.path()),
            Err(WorkbenchError::MissingRepository { .. })
        ));
    }

    #[test]
    fn setup_command_runs_with_literal_arguments_in_the_new_worktree() {
        let fixture = Fixture::new();
        assert_eq!(
            WorktreeManager::load_repo_config(&fixture.repo).unwrap(),
            None
        );
        fs::write(
            fixture.repo.join(".slateyard.toml"),
            "board = \"demo\"\n[worktree]\nsetup = [\"touch\", \"$HOME; made by setup\"]\n",
        )
        .unwrap();
        let config = WorktreeManager::load_repo_config(&fixture.repo)
            .unwrap()
            .unwrap();
        assert_eq!(config.board, "demo");

        let binding = fixture.manager.provision(&fixture.spec()).unwrap();
        let path = Path::new(&binding.path);
        assert!(path.join("$HOME; made by setup").is_file());
        assert!(!fixture.repo.join("$HOME; made by setup").exists());

        fs::write(
            fixture.repo.join(".slateyard.toml"),
            "board = \"demo\"\n[worktree]\nsetup = [\"sh\", \"-c\", \"echo broken >&2; exit 3\"]\n",
        )
        .unwrap();
        match fixture.manager.provision(&fixture.spec()) {
            Err(WorkbenchError::SetupFailed {
                status,
                stderr,
                binding,
                ..
            }) => {
                assert_eq!(status, Some(3));
                assert_eq!(stderr, "broken");
                assert!(Path::new(&binding.path).is_dir());
            }
            other => panic!("expected setup failure, got {other:?}"),
        }

        fs::write(fixture.repo.join(".slateyard.toml"), "board = [").unwrap();
        assert!(matches!(
            fixture.manager.provision(&fixture.spec()),
            Err(WorkbenchError::Config { .. })
        ));
    }

    #[test]
    fn setup_command_runs_before_the_proof_is_written() {
        let fixture = Fixture::new();
        // The script records whether the proof file exists while it runs.
        fs::write(
            fixture.repo.join(".slateyard.toml"),
            "board = \"demo\"\n[worktree]\nsetup = [\"sh\", \"-c\", \"if test -e \\\"$(git rev-parse --git-dir)/slateyard-proof\\\"; then echo present; else echo absent; fi > proof-during-setup\"]\n",
        )
        .unwrap();
        let spec = fixture.spec();
        let binding = fixture.manager.provision(&spec).unwrap();
        let path = Path::new(&binding.path);
        assert_eq!(
            fs::read_to_string(path.join("proof-during-setup")).unwrap(),
            "absent\n",
            "setup must not see the lease proof"
        );
        assert_eq!(
            WorktreeManager::read_proof(path).unwrap(),
            Some(spec.proof),
            "the proof is written once setup succeeded"
        );

        // A failed setup leaves no proof behind either.
        fs::write(
            fixture.repo.join(".slateyard.toml"),
            "board = \"demo\"\n[worktree]\nsetup = [\"sh\", \"-c\", \"exit 3\"]\n",
        )
        .unwrap();
        let Err(WorkbenchError::SetupFailed { binding, .. }) =
            fixture.manager.provision(&fixture.spec())
        else {
            panic!("expected setup failure");
        };
        assert_eq!(
            WorktreeManager::read_proof(Path::new(&binding.path)).unwrap(),
            None
        );
    }

    /// Kills the isolated tmux server even when an assertion fails.
    struct TmuxServer {
        backend: TmuxBackend,
    }

    impl TmuxServer {
        fn new(label: &str) -> Self {
            let socket = format!("slateyard-test-{}-{label}", std::process::id());
            Self {
                backend: TmuxBackend::with_socket_name(socket).config_file("/dev/null"),
            }
        }

        fn tmux(&self, args: &[&str]) -> std::process::Output {
            Command::new("tmux")
                .args(["-L", self.backend.socket_name()])
                .args(args)
                .env_remove("TMUX")
                .output()
                .unwrap()
        }
    }

    /// Where tmux puts the socket for `-L <name>`. Computed rather than queried
    /// because a server that already exited on its own leaves the file behind.
    fn socket_path(name: &str) -> PathBuf {
        let base = std::env::var_os("TMUX_TMPDIR")
            .filter(|value| !value.is_empty())
            .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
        let uid = tempfile::tempfile().unwrap().metadata().unwrap().uid();
        base.join(format!("tmux-{uid}")).join(name)
    }

    impl Drop for TmuxServer {
        fn drop(&mut self) {
            self.tmux(&["kill-server"]);
            let _ignored = fs::remove_file(socket_path(self.backend.socket_name()));
        }
    }

    fn session_spec(working_dir: &Path, command: &[&str]) -> SessionStartSpec {
        SessionStartSpec {
            board_name: "demo.board: one".to_owned(),
            thread_number: ThreadNumber::new(7).unwrap(),
            attempt_id: AttemptId::new(SystemIdSource.next_ulid()).unwrap(),
            actor: "codex-2;".to_owned(),
            working_dir: working_dir.to_path_buf(),
            proof_path: working_dir.join("proof"),
            socket_path: None,
            command: command.iter().map(|arg| (*arg).to_owned()).collect(),
            runner_options: slateyard_model::RunnerOptions::default(),
            thread_title: None,
        }
    }

    fn eventually<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
        let started = Instant::now();
        loop {
            if let Some(value) = probe() {
                return value;
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "timed out waiting for {what}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_for_exit(backend: &TmuxBackend, handle: &SessionHandle) -> Option<i32> {
        eventually("process exit", || match backend.observe(handle) {
            SessionState::Exited { code } => Some(code),
            SessionState::Alive => None,
            other => panic!("unexpected state {other:?}"),
        })
    }

    #[test]
    fn none_backend_hosts_nothing() {
        let backend = NoneBackend;
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(backend.kind(), RunnerKind::None);
        assert_eq!(
            backend.start(&session_spec(dir.path(), &["true"])).unwrap(),
            None
        );
        let handle = SessionHandle {
            kind: RunnerKind::None,
            attempt_id: AttemptId::new("01TEST").unwrap(),
            session_id: "none".to_owned(),
            pane_id: None,
            link: None,
        };
        assert_eq!(backend.observe(&handle), SessionState::Missing);
        assert!(backend.request_stop(&handle).is_ok());
        assert!(backend.preview(&handle, 10).is_err());
        assert!(backend.attach_command(&handle).is_err());
        assert!(backend.check_available().is_ok());
    }

    #[test]
    fn tmux_session_lifecycle() {
        let server = TmuxServer::new("lifecycle");
        let backend: &dyn SessionBackend = &server.backend;
        let dir = tempfile::tempdir().unwrap();
        assert!(backend.check_available().unwrap().starts_with("tmux "));

        let spec = session_spec(dir.path(), &["sleep", "30"]);
        let handle = backend.start(&spec).unwrap().unwrap();
        assert_eq!(
            handle.session_id,
            tmux_session_name(&spec.board_name, spec.thread_number, &spec.attempt_id).unwrap()
        );
        assert_eq!(
            handle.session_id,
            format!("sy-demo-board--one-7-{}", spec.attempt_id)
        );
        assert!(handle.pane_id.as_deref().unwrap().starts_with('%'));
        assert_eq!(backend.observe(&handle), SessionState::Alive);
        backend.preview(&handle, 20).unwrap();
        assert!(backend.start(&spec).is_err(), "duplicate session accepted");
        assert_eq!(backend.observe(&handle), SessionState::Alive);

        let attach = backend.attach_command(&handle).unwrap();
        assert_eq!(attach.program, "tmux");
        assert_eq!(
            attach.args,
            [
                "-L",
                server.backend.socket_name(),
                "attach-session",
                "-t",
                &handle.session_id
            ]
        );

        // A second session keeps the server up, covering "session missing, server alive".
        let keeper = backend
            .start(&session_spec(dir.path(), &["sleep", "30"]))
            .unwrap()
            .unwrap();
        backend.request_stop(&handle).unwrap();
        assert_eq!(backend.observe(&handle), SessionState::Missing);
        backend.request_stop(&handle).unwrap();
        assert!(backend.preview(&handle, 5).is_err());
        assert_eq!(backend.observe(&keeper), SessionState::Alive);

        // And with no server left at all.
        backend.request_stop(&keeper).unwrap();
        eventually("server shutdown", || {
            (!server.tmux(&["list-sessions"]).status.success()).then_some(())
        });
        assert_eq!(backend.observe(&keeper), SessionState::Missing);
        backend.request_stop(&keeper).unwrap();
    }

    #[test]
    fn tmux_reports_the_exit_code_of_short_commands() {
        let server = TmuxServer::new("exit");
        let dir = tempfile::tempdir().unwrap();
        // Repeated to expose any race between process exit and `remain-on-exit`.
        for _ in 0..10 {
            let handle = server
                .backend
                .start(&session_spec(dir.path(), &["sh", "-c", "echo hi; exit 7"]))
                .unwrap()
                .unwrap();
            assert_eq!(wait_for_exit(&server.backend, &handle), Some(7));
            let preview = server.backend.preview(&handle, 50).unwrap();
            assert!(preview.contains("hi"), "{preview:?}");
            server.backend.request_stop(&handle).unwrap();
        }
    }

    /// Take the place of an exiting tmux server: accept `connections` clients, drop each
    /// unanswered, then stop listening. Returns how many were dropped.
    fn exiting_server(server: &TmuxServer, connections: usize) -> thread::JoinHandle<usize> {
        let path = socket_path(server.backend.socket_name());
        let _exists = fs::DirBuilder::new()
            .mode(0o700)
            .create(path.parent().unwrap());
        let listener = UnixListener::bind(path).unwrap();
        thread::spawn(move || listener.incoming().take(connections).count())
    }

    #[test]
    fn tmux_start_survives_a_server_that_is_exiting() {
        let server = TmuxServer::new("exiting");
        let dir = tempfile::tempdir().unwrap();
        let exiting = exiting_server(&server, 2);
        let handle = server
            .backend
            .start(&session_spec(dir.path(), &["sh", "-c", "echo run >> log"]))
            .unwrap()
            .unwrap();
        assert_eq!(exiting.join().unwrap(), 2);
        assert_eq!(wait_for_exit(&server.backend, &handle), Some(0));
        assert_eq!(fs::read_to_string(dir.path().join("log")).unwrap(), "run\n");
        // Only the agent's session is left, not the one that held the server.
        let sessions = server.tmux(&["list-sessions", "-F", "#{session_name}"]);
        assert_eq!(
            String::from_utf8_lossy(&sessions.stdout).trim(),
            handle.session_id
        );
    }

    #[test]
    fn tmux_start_gives_up_when_servers_keep_exiting() {
        let server = TmuxServer::new("give-up");
        let dir = tempfile::tempdir().unwrap();
        let exiting = exiting_server(&server, 5);
        let error = server
            .backend
            .start(&session_spec(dir.path(), &["sh", "-c", "echo run >> log"]))
            .unwrap_err();
        assert!(error.to_string().contains("server exited"), "{error}");
        assert_eq!(exiting.join().unwrap(), 5);
        assert!(!dir.path().join("log").exists());
    }

    #[test]
    fn tmux_never_starts_a_command_twice_when_the_server_dies() {
        for round in 0..10 {
            let server = TmuxServer::new(&format!("crash-{round}"));
            let dir = tempfile::tempdir().unwrap();
            // The parent of a pane's process is the tmux server. Depending on timing, `start`
            // reports the session or the lost server; the command ran either way.
            let script = "echo run >> log; kill -9 $PPID";
            let _either = server
                .backend
                .start(&session_spec(dir.path(), &["sh", "-c", script]));
            let log = || fs::read_to_string(dir.path().join("log")).unwrap_or_default();
            eventually("the command", || (!log().is_empty()).then_some(()));
            // Leave a wrongly repeated command time to show up.
            thread::sleep(Duration::from_millis(50));
            assert_eq!(log(), "run\n");
        }
    }

    #[test]
    fn tmux_passes_arguments_directory_and_environment_literally() {
        let server = TmuxServer::new("literal");
        let temp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(temp.path()).unwrap();
        let dir = base.join("work #(touch injected) #{pane_id};");
        fs::create_dir(&dir).unwrap();

        let script = r#"printf '[%s]\n' "$@" "$SLATEYARD_BOARD" "$SLATEYARD_THREAD" "$SLATEYARD_AGENT" "$SLATEYARD_PROOF_PATH" > out.tmp; mv out.tmp out"#;
        let spec = session_spec(
            &dir,
            &[
                "sh",
                "-c",
                script,
                "sh",
                ";",
                "kill-server",
                "a;",
                r"b\;",
                "#{pane_id}",
                "$HOME",
                "",
            ],
        );
        let handle = server.backend.start(&spec).unwrap().unwrap();
        assert_eq!(wait_for_exit(&server.backend, &handle), Some(0));
        let expected = [
            ";",
            "kill-server",
            "a;",
            r"b\;",
            "#{pane_id}",
            "$HOME",
            "",
            "demo.board: one",
            "7",
            "codex-2;",
            dir.join("proof").to_str().unwrap(),
        ]
        .map(|value| format!("[{value}]\n"))
        .concat();
        assert_eq!(fs::read_to_string(dir.join("out")).unwrap(), expected);
        assert!(!base.join("injected").exists());
        assert!(!dir.join("injected").exists());

        // A one-element command is a program path, never a shell string.
        let tool = dir.join("my tool; false");
        fs::write(&tool, "#!/bin/sh\nexit 5\n").unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        let handle = server
            .backend
            .start(&session_spec(&dir, &[tool.to_str().unwrap()]))
            .unwrap()
            .unwrap();
        assert_eq!(wait_for_exit(&server.backend, &handle), Some(5));

        // No command starts a plain shell.
        let shell = server
            .backend
            .start(&session_spec(&dir, &[]))
            .unwrap()
            .unwrap();
        assert_eq!(server.backend.observe(&shell), SessionState::Alive);

        let missing = session_spec(&dir.join("nope"), &["true"]);
        assert!(matches!(
            server.backend.start(&missing),
            Err(WorkbenchError::InvalidInput(_))
        ));
    }
}
