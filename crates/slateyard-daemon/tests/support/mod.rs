//! Shared real-process harness for the daemon end-to-end tests.
//!
//! Every test runs the real `slateyard-daemon` binary in its own temporary directory with its
//! own socket, database, worktree root, and dedicated tmux server (`-L slateyard-e2e-<pid>-<n>`,
//! configured from `/dev/null`). A drop guard kills the daemon and that tmux server, so a
//! failing test leaves no processes behind.

#![allow(
    dead_code,
    clippy::expect_used,
    clippy::panic,
    reason = "each test binary uses a different part of the harness; fixtures fail loudly"
)]

use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use slateyard_api::Response;
use slateyard_client::{
    ClaimParams, ClientError, InitBoardParams, PostCardParams, SlateyardClient,
};
use slateyard_model::{
    ErrorCode, LeaseProof, RunnerKind, SessionHandle, SessionState, ThreadNumber,
};
use slateyard_workbench::{SessionBackend as _, TmuxBackend, WorktreeManager};
use tempfile::TempDir;

pub const DAEMON: &str = env!("CARGO_BIN_EXE_slateyard-daemon");
pub const READY_TIMEOUT: Duration = Duration::from_secs(20);
pub const EXIT_TIMEOUT: Duration = Duration::from_secs(20);
pub const POLL: Duration = Duration::from_millis(20);

/// Variables that would point a child process at the user's own Slateyard, Git, or tmux.
pub const SCRUBBED_ENV: &[&str] = &[
    "SLATEYARD_SOCKET",
    "SLATEYARD_DATA_DIR",
    "SLATEYARD_AGENT",
    "SLATEYARD_BOARD",
    "SLATEYARD_THREAD",
    "SLATEYARD_PROOF_PATH",
    "TMUX",
    "TMUX_PANE",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
];

pub static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

/// An isolated daemon environment. Dropping it kills every process it started.
pub struct Harness {
    pub dir: TempDir,
    pub socket: PathBuf,
    pub db: PathBuf,
    pub worktrees: PathBuf,
    pub tmux_socket: String,
    pub lua_worker: PathBuf,
    /// `PATH` of the daemon, when it must not see every installed program.
    pub path: Option<PathBuf>,
    /// Flags appended to every daemon invocation, for example `--t3-bin <fake>`.
    pub extra_flags: Vec<String>,
    /// How often the daemon expires dead leases.
    pub sweep_interval_ms: u64,
    pub daemon: Option<Child>,
}

impl Harness {
    pub fn new() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let dir = tempfile::Builder::new()
            .prefix("sy-e2e")
            .tempdir()
            .expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical tempdir");
        Self {
            socket: root.join("run").join("daemon.sock"),
            db: root.join("data").join("slateyard.db"),
            worktrees: root.join("data").join("worktrees"),
            tmux_socket: format!("slateyard-e2e-{}-{id}", std::process::id()),
            lua_worker: lua_worker_path(),
            path: None,
            extra_flags: Vec::new(),
            sweep_interval_ms: 100,
            dir,
            daemon: None,
        }
    }

    pub fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().expect("canonical tempdir")
    }

    pub fn log_path(&self) -> PathBuf {
        self.root().join("daemon.log")
    }

    pub fn log(&self) -> String {
        fs::read_to_string(self.log_path()).unwrap_or_default()
    }

    pub fn daemon_flags(&self) -> Vec<String> {
        let mut flags = vec![
            "--socket".to_owned(),
            path_str(&self.socket),
            "--db".to_owned(),
            path_str(&self.db),
            "--worktrees-root".to_owned(),
            path_str(&self.worktrees),
            "--tmux-socket".to_owned(),
            self.tmux_socket.clone(),
            "--tmux-config".to_owned(),
            "/dev/null".to_owned(),
            "--sweep-interval-ms".to_owned(),
            self.sweep_interval_ms.to_string(),
            "--lua-worker".to_owned(),
            path_str(&self.lua_worker),
        ];
        flags.extend(self.extra_flags.iter().cloned());
        flags
    }

    pub fn spawn_daemon(&mut self) {
        assert!(self.daemon.is_none(), "a daemon is already running");
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path())
            .expect("daemon log");
        let mut command = Command::new(DAEMON);
        command
            .args(self.daemon_flags())
            .env("SLATEYARD_LOG", "debug")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        isolate(&mut command, &self.root());
        if let Some(path) = &self.path {
            command.env("PATH", path);
        }
        self.daemon = Some(command.spawn().expect("spawn slateyard-daemon"));
        self.wait_ready();
    }

    pub fn wait_ready(&mut self) {
        let deadline = deadline(READY_TIMEOUT);
        loop {
            if self.client().ping().is_ok() {
                return;
            }
            if let Some(child) = self.daemon.as_mut()
                && let Some(status) = child.try_wait().expect("try_wait")
            {
                panic!("daemon exited early with {status}:\n{}", self.log());
            }
            assert!(
                Instant::now() < deadline,
                "daemon did not become ready:\n{}",
                self.log()
            );
            thread::sleep(POLL);
        }
    }

    pub fn client(&self) -> SlateyardClient {
        SlateyardClient::new(&self.socket).with_timeout(Duration::from_mins(1))
    }

    /// `SIGKILL` the daemon, as a crash or OOM kill would.
    pub fn kill_daemon(&mut self) {
        let mut child = self.daemon.take().expect("running daemon");
        child.kill().expect("SIGKILL daemon");
        child.wait().expect("reap daemon");
    }

    /// Ask the daemon to shut down and wait for the process to exit cleanly.
    pub fn stop_daemon(&mut self) {
        self.client().shutdown().expect("shutdown");
        let mut child = self.daemon.take().expect("running daemon");
        let status = wait_for_exit(&mut child);
        assert!(
            status.success(),
            "daemon exited with {status}:\n{}",
            self.log()
        );
        assert!(!self.socket.exists(), "daemon left its socket behind");
    }

    pub fn tmux(&self) -> TmuxBackend {
        TmuxBackend::with_socket_name(&self.tmux_socket).config_file("/dev/null")
    }

    pub fn init_repo(&self) -> PathBuf {
        let repo = self.root().join("repo");
        fs::create_dir_all(&repo).expect("repo dir");
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("README.md"), "# demo\n").expect("readme");
        git(&repo, &["add", "README.md"]);
        git(&repo, &["commit", "-q", "-m", "initial"]);
        repo
    }

    /// Run the real `slateyard` CLI with `--json` and decode the response.
    pub fn cli(&self, cli: &Path, cwd: &Path, args: &[&str]) -> Response {
        let output = self.cli_output(cli, cwd, args);
        assert!(
            output.status.success(),
            "slateyard {args:?} failed ({}): {}\n--- daemon log ---\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
            self.log()
        );
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "slateyard {args:?} printed non-response JSON ({error}): {}",
                String::from_utf8_lossy(&output.stdout)
            )
        })
    }

    pub fn cli_output(&self, cli: &Path, cwd: &Path, args: &[&str]) -> Output {
        let mut command = Command::new(cli);
        command
            .arg("--json")
            .arg("--no-auto-start")
            .arg("--socket")
            .arg(&self.socket)
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::null());
        isolate(&mut command, &self.root());
        command.output().expect("run slateyard CLI")
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(mut child) = self.daemon.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Ok(pid) = fs::read_to_string(self.root().join("autostart.pid")) {
            let _ = Command::new("kill")
                .args(["-9", pid.trim()])
                .stderr(Stdio::null())
                .status();
        }
        let _ = Command::new("tmux")
            .args(["-L", &self.tmux_socket, "kill-server"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        // tmux leaves its socket file behind when the server exits.
        if let Ok(metadata) = fs::metadata(self.dir.path()) {
            let tmux_dir = std::env::var_os("TMUX_TMPDIR")
                .filter(|dir| !dir.is_empty())
                .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
                .join(format!("tmux-{}", metadata.uid()));
            let _ = fs::remove_file(tmux_dir.join(&self.tmux_socket));
        }
    }
}

pub fn isolate(command: &mut Command, root: &Path) {
    for name in SCRUBBED_ENV {
        command.env_remove(name);
    }
    command
        .env("SLATEYARD_DATA_DIR", root.join("data"))
        // Never reach a Latchrun service the developer has running.
        .env("LATCHRUN_RUNTIME_DIR", root.join("latchrun"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Slateyard E2E")
        .env("GIT_AUTHOR_EMAIL", "e2e@example.invalid")
        .env("GIT_COMMITTER_NAME", "Slateyard E2E")
        .env("GIT_COMMITTER_EMAIL", "e2e@example.invalid");
}

pub fn git(dir: &Path, args: &[&str]) {
    let mut command = Command::new("git");
    command.args(args).current_dir(dir).stdin(Stdio::null());
    isolate(&mut command, dir);
    let output = command.output().expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

pub fn path_str(path: &Path) -> String {
    path.to_str().expect("UTF-8 path").to_owned()
}

pub fn deadline(timeout: Duration) -> Instant {
    Instant::now().checked_add(timeout).expect("deadline")
}

pub fn wait_for_exit(child: &mut Child) -> std::process::ExitStatus {
    let deadline = deadline(EXIT_TIMEOUT);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return status;
        }
        assert!(Instant::now() < deadline, "daemon did not exit");
        thread::sleep(POLL);
    }
}

pub fn tmux_available() -> bool {
    let available = Command::new("tmux")
        .arg("-V")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !available {
        eprintln!("skipping: tmux is not installed");
    }
    available
}

/// The `slateyard` CLI binary next to the daemon, built by any workspace-wide `cargo test`.
pub fn cli_binary() -> Option<PathBuf> {
    let cli = Path::new(DAEMON).with_file_name("slateyard");
    if cli.is_file() {
        Some(cli)
    } else {
        eprintln!(
            "skipping: {} is missing; run `cargo build -p slateyard-cli` or the workspace tests",
            cli.display()
        );
        None
    }
}

/// The confined Lua worker next to the daemon, built by any workspace-wide `cargo test`.
pub fn lua_worker_path() -> PathBuf {
    Path::new(DAEMON).with_file_name("slateyard-lua-worker")
}

pub fn thread_number(value: u64) -> ThreadNumber {
    ThreadNumber::new(value).expect("thread number")
}

pub fn api_code(error: &ClientError) -> ErrorCode {
    error
        .api_error()
        .unwrap_or_else(|| panic!("expected a daemon error, got {error}"))
        .code
}

/// The runner session must be gone once its lease is released.
pub fn assert_session_stopped(tmux: &TmuxBackend, session: &SessionHandle) {
    let state = tmux.observe(session);
    assert!(
        matches!(state, SessionState::Missing | SessionState::Exited { .. }),
        "session still running after release: {state:?}"
    );
}

/// Register a Git-backed board for `repo`, as `slateyard init` would.
pub fn init_git_board(client: &SlateyardClient, name: &str, repo: &Path) {
    let common_dir = WorktreeManager::resolve_git_common_dir(repo).expect("git common dir");
    client
        .init_board(InitBoardParams {
            name: name.to_owned(),
            repo_root: Some(path_str(repo)),
            git_common_dir: Some(path_str(&common_dir)),
            default_channel: None,
        })
        .expect("init board");
}

pub fn claim(
    board: &str,
    thread: u64,
    actor: &str,
    runner: RunnerKind,
    worktree: bool,
) -> ClaimParams {
    ClaimParams {
        board: board.to_owned(),
        thread: Some(thread_number(thread)),
        channel: None,
        label: None,
        actor: actor.to_owned(),
        ttl_secs: Some(600),
        worktree,
        runner,
        command: if runner == RunnerKind::Tmux {
            vec!["sleep".to_owned(), "30".to_owned()]
        } else {
            Vec::new()
        },
        runner_options: slateyard_model::RunnerOptions::default(),
        base_commit: None,
        from_attempt: None,
        resume: false,
    }
}

pub fn post(
    board: &str,
    thread: u64,
    card_type: &str,
    data: serde_json::Value,
    proof: Option<LeaseProof>,
) -> PostCardParams {
    PostCardParams {
        board: board.to_owned(),
        thread: thread_number(thread),
        card_type: card_type.to_owned(),
        data,
        proof,
    }
}
