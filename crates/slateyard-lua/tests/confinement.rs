//! OS confinement of the live `slateyard-lua-worker` process, observed through `/proc`.
//!
//! This file holds a single test so its process has exactly one worker child.
#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test helpers outside #[test] functions should fail loudly, as clippy.toml allows in tests"
)]

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::Path;

use serde_json::json;
use slateyard_lua::{
    ExecutionContext, ExecutionLimits, LuaRuntimeError, SnapshotQuery, SnapshotReader,
    SnapshotReply, WorkerSupervisor,
};

#[derive(Debug, Default)]
struct Observation {
    limits: String,
    status: String,
    environ: Vec<u8>,
    fds: Vec<String>,
}

/// Inspects the worker while it is blocked waiting for this query's reply.
#[derive(Default)]
struct Inspector {
    seen: RefCell<Option<Observation>>,
}

fn worker_child() -> Option<u32> {
    let me = std::process::id();
    fs::read_dir("/proc").ok()?.flatten().find_map(|entry| {
        let candidate: u32 = entry.file_name().to_str()?.parse().ok()?;
        let stat = fs::read_to_string(format!("/proc/{candidate}/stat")).ok()?;
        let (head, tail) = stat.rsplit_once(')')?;
        let ppid: u32 = tail.split_whitespace().nth(1)?.parse().ok()?;
        (ppid == me && head.contains("slateyard-lua-w")).then_some(candidate)
    })
}

impl SnapshotReader for Inspector {
    fn query(&self, _query: SnapshotQuery) -> Result<SnapshotReply, LuaRuntimeError> {
        let pid = worker_child().expect("worker child process");
        let mut fds: Vec<String> = fs::read_dir(format!("/proc/{pid}/fd"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        fds.sort();
        *self.seen.borrow_mut() = Some(Observation {
            limits: fs::read_to_string(format!("/proc/{pid}/limits")).unwrap(),
            status: fs::read_to_string(format!("/proc/{pid}/status")).unwrap(),
            environ: fs::read(format!("/proc/{pid}/environ")).unwrap(),
            fds,
        });
        Ok(SnapshotReply::Thread(None))
    }
}

fn limit(limits: &str, name: &str) -> Vec<String> {
    let line = limits
        .lines()
        .find(|line| line.starts_with(name))
        .unwrap_or_else(|| panic!("{name} missing from {limits}"));
    line.trim_start_matches(name)
        .split_whitespace()
        .take(2)
        .map(str::to_owned)
        .collect()
}

fn non_cloexec_self_fds() -> BTreeSet<String> {
    const O_CLOEXEC: u64 = 0o2_000_000;
    let mut inherited = BTreeSet::from(["0".to_owned(), "1".to_owned(), "2".to_owned()]);
    let Ok(entries) = fs::read_dir("/proc/self/fdinfo") else {
        return inherited;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Ok(info) = fs::read_to_string(entry.path())
            && let Some(flags_line) = info.lines().find(|line| line.starts_with("flags:"))
            && let Some(octal) = flags_line.split_whitespace().nth(1)
            && let Ok(flags) = u64::from_str_radix(octal, 8)
            && (flags & O_CLOEXEC) == 0
        {
            inherited.insert(name);
        }
    }
    inherited
}

#[test]
fn worker_runs_confined_with_no_env_no_extra_fds_and_no_new_privileges() {
    let sentinel_file = File::open("/dev/null").unwrap();
    let sentinel_fd = sentinel_file.as_raw_fd().to_string();
    let allowed_fds = non_cloexec_self_fds();

    let ctx = ExecutionContext {
        actor: "agent-a".to_owned(),
        now_ms: 0,
        entry_name: "probe".to_owned(),
        entry_source: "return function()\n\treturn slateyard.thread(1)\nend\n".to_owned(),
        libraries: BTreeMap::new(),
        input: json!(null),
        limits: ExecutionLimits::default(),
        context: slateyard_lua::ScriptContext::default(),
    };
    let inspector = Inspector::default();
    let plan = WorkerSupervisor::execute(
        Path::new(env!("CARGO_BIN_EXE_slateyard-lua-worker")),
        &ctx,
        &inspector,
    )
    .unwrap();
    assert_eq!(plan.result, serde_json::Value::Null);
    drop(sentinel_file);

    let seen = inspector
        .seen
        .borrow_mut()
        .take()
        .expect("worker queried the snapshot");
    assert_eq!(limit(&seen.limits, "Max open files"), ["3", "3"]);
    assert_eq!(limit(&seen.limits, "Max file size"), ["0", "0"]);
    assert_eq!(limit(&seen.limits, "Max core file size"), ["0", "0"]);
    assert_eq!(limit(&seen.limits, "Max processes"), ["0", "0"]);
    assert!(
        seen.status.lines().any(|line| line == "NoNewPrivs:\t1"),
        "{}",
        seen.status
    );
    assert!(seen.environ.is_empty(), "worker environment must be empty");
    assert!(
        !seen.fds.contains(&sentinel_fd),
        "worker must not inherit Rust-opened CLOEXEC descriptors (saw fd {sentinel_fd})"
    );
    let unexpected: Vec<&String> = seen
        .fds
        .iter()
        .filter(|fd| !allowed_fds.contains(*fd))
        .collect();
    assert!(
        unexpected.is_empty(),
        "worker opened unexpected descriptors: {unexpected:?}"
    );
}
