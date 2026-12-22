//! Deterministic simulation of the fenced lease state machine.
//!
//! Each run drives the real `BoardStore` on a temporary `SQLite` file with a seeded RNG, a
//! simulated `CLOCK_BOOTTIME` (advance, suspend, wall-clock jumps, reboots), and sequential
//! IDs. A small reference model predicts every outcome, and the store's state is compared
//! with the model after every step.
//!
//! Reproduce a failure with `SLATEYARD_SIM_SEED=<seed>`; widen the search with
//! `SLATEYARD_SIM_EXTRA_SEEDS=<count>` and `SLATEYARD_SIM_STEPS=<steps>`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "simulation helpers outside #[test] functions should fail loudly, as clippy.toml allows in tests"
)]

mod support;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use serde_json::json;
use slateyard_core::{
    BoardStore, CancelThread, Cancelled, CardPosted, ClaimThread, Claimed, CoreError,
    CreateChannel, CreateThread, CreateThreadResult, EventQuery, InitBoard, PostCard, ReleaseLease,
    RenewLease, Renewed, ReopenThread, ThreadFilter, WriteContext,
};
use slateyard_model::{
    AttemptDisposition, AttemptId, BoardEvent, EffectKind, EffectStatus, ErrorCode, EventSeq,
    InstanceId, LeaseProof, RunnerKind, Thread, ThreadNumber, ThreadState,
};
use support::{SimClock, SimIds, ctx};

/// Evaluate a store call before borrowing the simulation for error reporting.
macro_rules! ok {
    ($sim:expr, $what:expr, $call:expr $(,)?) => {{
        let result = $call;
        $sim.ok($what, result)
    }};
}

const BOARD: &str = "sim";
const ACTORS: [&str; 4] = ["claude-1", "codex-2", "gemini-3", "human"];
const CHANNELS: [&str; 2] = ["general", "backend"];
const LABELS: [&str; 2] = ["api", "ui"];
const KEYS: [&str; 2] = ["maintenance/weekly", "triage/daily"];
const PROGRESS: [&str; 3] = ["status", "result", "handoff"];
const TTLS_SECS: [u64; 3] = [120, 300, 1_200];
const MAX_THREADS: usize = 10;
const MAX_BACKUPS: usize = 4;
const TRACE_TAIL: usize = 40;

/// Seeds run on every `cargo test`.
const DEFAULT_SEEDS: [u64; 8] = [
    1,
    7,
    42,
    1_337,
    0xC0FF_EE00,
    0xDEAD_BEEF,
    20_261_205,
    0x5EED_5EED_5EED,
];
const DEFAULT_STEPS: usize = 400;

fn n(value: u64) -> ThreadNumber {
    ThreadNumber::new(value).unwrap()
}

const fn secs_to_ns(secs: u64) -> u64 {
    secs.checked_mul(1_000_000_000).unwrap()
}

const fn secs_to_ms(secs: u64) -> u64 {
    secs.checked_mul(1_000).unwrap()
}

/// Terminal or active state the model expects for each attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    Active,
    Released,
    Completed,
    Expired,
    Invalidated,
}

impl Fate {
    const fn matches(self, disposition: AttemptDisposition) -> bool {
        matches!(
            (self, disposition),
            (Self::Active, AttemptDisposition::Active)
                | (Self::Released, AttemptDisposition::Released)
                | (Self::Completed, AttemptDisposition::Completed)
                | (Self::Expired, AttemptDisposition::Expired)
                | (Self::Invalidated, AttemptDisposition::Invalidated)
        )
    }
}

#[derive(Debug, Clone)]
struct Lease {
    proof: LeaseProof,
    clock_id: String,
    deadline_ns: u64,
    ttl_secs: u64,
    runner: bool,
}

#[derive(Debug, Clone)]
struct ModelThread {
    number: u64,
    channel: &'static str,
    labels: Vec<&'static str>,
    external_key: Option<&'static str>,
    state: ThreadState,
    last_epoch: u64,
    cards: usize,
    holder: Option<Lease>,
}

/// Reference model of board ownership.
#[derive(Debug, Clone)]
struct Model {
    instance_id: InstanceId,
    threads: Vec<ModelThread>,
    fates: HashMap<AttemptId, Fate>,
}

impl Model {
    fn live(lease: &Lease, clock: &SimClock) -> bool {
        lease.clock_id == clock.clock_id() && clock.monotonic_ns() < lease.deadline_ns
    }

    fn thread(&self, number: u64) -> &ModelThread {
        self.threads.iter().find(|t| t.number == number).unwrap()
    }

    /// The open thread carrying `key`, which a keyed create must return.
    fn open_with_key(&self, key: &str) -> Option<&ModelThread> {
        self.threads
            .iter()
            .find(|t| t.state == ThreadState::Open && t.external_key == Some(key))
    }

    fn thread_mut(&mut self, number: u64) -> &mut ModelThread {
        self.threads
            .iter_mut()
            .find(|t| t.number == number)
            .unwrap()
    }

    /// Outcome of checking `proof` under the write lock.
    fn check_proof(&self, proof: &LeaseProof, clock: &SimClock) -> Result<(), ErrorCode> {
        if proof.instance_id != self.instance_id {
            return Err(ErrorCode::LeaseStale);
        }
        match self.fates.get(&proof.attempt_id) {
            None | Some(Fate::Released | Fate::Completed | Fate::Invalidated) => {
                Err(ErrorCode::LeaseStale)
            }
            Some(Fate::Expired) => Err(ErrorCode::LeaseExpired),
            Some(Fate::Active) => {
                let lease = self
                    .thread(proof.thread_number.get())
                    .holder
                    .as_ref()
                    .filter(|l| l.proof.attempt_id == proof.attempt_id)
                    .expect("active attempt must be the holder");
                if Self::live(lease, clock) {
                    Ok(())
                } else {
                    Err(ErrorCode::LeaseExpired)
                }
            }
        }
    }

    /// Oldest open thread without a live lease matching the filters.
    fn next_claimable(
        &self,
        channel: Option<&str>,
        label: Option<&str>,
        clock: &SimClock,
    ) -> Option<u64> {
        self.threads
            .iter()
            .filter(|t| t.state == ThreadState::Open)
            .filter(|t| channel.is_none_or(|c| t.channel == c))
            .filter(|t| label.is_none_or(|l| t.labels.contains(&l)))
            .filter(|t| t.holder.as_ref().is_none_or(|l| !Self::live(l, clock)))
            .map(|t| t.number)
            .min()
    }
}

/// A successful request that carried a request ID, kept for retry checks.
#[derive(Debug, Clone)]
enum Retry {
    Claim(WriteContext, ClaimThread, Box<Claimed>),
    Renew(WriteContext, RenewLease, Renewed),
    Post(WriteContext, PostCard, Box<CardPosted>),
    Create(WriteContext, CreateThread, Box<CreateThreadResult>),
    Cancel(WriteContext, CancelThread, Box<Cancelled>),
    Reopen(WriteContext, ReopenThread, Box<Thread>),
}

struct Sim {
    seed: u64,
    rng: StdRng,
    clock: Arc<SimClock>,
    ids: Arc<SimIds>,
    dir: tempfile::TempDir,
    db_path: PathBuf,
    store: BoardStore,
    model: Model,
    issued: Vec<LeaseProof>,
    retry: Option<Retry>,
    backups: Vec<(PathBuf, Model)>,
    cursor: EventSeq,
    epoch_floor: BTreeMap<u64, u64>,
    step: usize,
    trace: Vec<String>,
    stats: BTreeMap<&'static str, u64>,
    counter: u64,
}

/// Summary printed after each seed.
struct RunReport {
    steps: usize,
    simulated: Duration,
    stats: BTreeMap<&'static str, u64>,
}

impl Sim {
    fn new(seed: u64) -> Self {
        let clock = SimClock::new();
        let ids = SimIds::new();
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("board.db");
        let mut store = BoardStore::open(&db_path, clock.clone(), ids.clone()).unwrap();
        store
            .init_board(
                &ctx("human"),
                &InitBoard {
                    name: BOARD.into(),
                    repo_root: Some("/repo".into()),
                    git_common_dir: Some("/repo/.git".into()),
                    default_channel: None,
                },
            )
            .unwrap();
        store
            .create_channel(
                &ctx("human"),
                &CreateChannel {
                    board: BOARD.into(),
                    name: "backend".into(),
                    default_schema_id: None,
                },
            )
            .unwrap();
        let model = Model {
            instance_id: store.instance_id().unwrap(),
            threads: Vec::new(),
            fates: HashMap::new(),
        };
        let cursor = store.cursor().unwrap();
        Self {
            seed,
            rng: StdRng::seed_from_u64(seed),
            clock,
            ids,
            dir,
            db_path,
            store,
            model,
            issued: Vec::new(),
            retry: None,
            backups: Vec::new(),
            cursor,
            epoch_floor: BTreeMap::new(),
            step: 0,
            trace: Vec::new(),
            stats: BTreeMap::new(),
            counter: 0,
        }
    }

    // -- harness -----------------------------------------------------------------------

    fn fail(&self, message: &str) -> ! {
        let start = self.trace.len().saturating_sub(TRACE_TAIL);
        panic!(
            "simulation failed (seed {seed}, step {step}): {message}\n\
             reproduce with SLATEYARD_SIM_SEED={seed}\nlast operations:\n  {trace}",
            seed = self.seed,
            step = self.step,
            trace = self.trace[start..].join("\n  "),
        );
    }

    fn check(&self, condition: bool, message: impl FnOnce() -> String) {
        if !condition {
            self.fail(&message());
        }
    }

    fn note(&mut self, op: &'static str, detail: &str) {
        let count = self.stats.entry(op).or_default();
        *count = count.saturating_add(1);
        self.trace.push(format!("#{} {op}: {detail}", self.step));
    }

    fn ok<T>(&self, what: &str, result: Result<T, CoreError>) -> T {
        result.unwrap_or_else(|error| self.fail(&format!("{what} failed unexpectedly: {error}")))
    }

    fn expect_code<T: std::fmt::Debug>(
        &self,
        what: &str,
        result: Result<T, CoreError>,
        code: ErrorCode,
    ) -> CoreError {
        match result {
            Ok(value) => self.fail(&format!(
                "{what} succeeded but expected {code:?}: {value:?}"
            )),
            Err(error) if error.code() == code => error,
            Err(error) => self.fail(&format!(
                "{what} returned {:?} ({error}) but expected {code:?}",
                error.code()
            )),
        }
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.rng.random_range(0..items.len())]
    }

    fn write_ctx(&mut self, actor: &str) -> WriteContext {
        if self.rng.random_bool(0.5) {
            self.counter = self.counter.checked_add(1).unwrap();
            support::ctx_req(actor, &format!("req-{}", self.counter))
        } else {
            ctx(actor)
        }
    }

    fn reopen(&mut self, path: PathBuf) {
        self.store = BoardStore::open(&path, self.clock.clone(), self.ids.clone()).unwrap();
        self.db_path = path;
    }

    /// Fetch every event after the cursor, checking strict sequence growth.
    fn new_events(&mut self) -> Vec<BoardEvent> {
        let mut all = Vec::new();
        loop {
            let page = ok!(
                self,
                "list_events_since",
                self.store.list_events_since(&EventQuery {
                    since: Some(self.cursor),
                    limit: 1_000,
                    ..EventQuery::default()
                }),
            );
            if page.is_empty() {
                break;
            }
            for event in &page {
                self.check(event.seq > self.cursor, || {
                    format!("event seq {} not after cursor {}", event.seq, self.cursor)
                });
                self.cursor = event.seq;
            }
            all.extend(page);
        }
        all
    }

    fn holders(&self) -> Vec<(u64, Lease)> {
        self.model
            .threads
            .iter()
            .filter_map(|t| t.holder.clone().map(|l| (t.number, l)))
            .collect()
    }

    // -- driver ------------------------------------------------------------------------

    fn run(mut self, steps: usize) -> RunReport {
        for _ in 0..3 {
            self.op_create();
        }
        for step in 0..steps {
            self.step = step;
            let roll = self.rng.random_range(0..108_u32);
            match roll {
                0..=5 => self.op_create(),
                6..=19 => self.op_claim(false),
                20..=25 => self.op_claim(true),
                26..=35 => self.op_post_progress(),
                36..=41 => self.op_post_unguarded(),
                42..=46 => self.op_post_stale(),
                47..=54 => self.op_renew(),
                55..=60 => self.op_release(),
                61..=65 => self.op_sweep(),
                66..=78 => self.op_advance(),
                79..=80 => self.op_suspend(),
                81..=82 => self.op_wall_jump(),
                83..=87 => self.op_deadline_race(),
                88..=91 => self.op_retry(false),
                92..=94 => self.op_retry(true),
                95 => self.op_reboot(),
                96 => self.op_restart(),
                97 => self.op_backup(),
                98 => self.op_restore(),
                99 => self.op_label(),
                100..=103 => self.op_cancel(),
                _ => self.op_reopen(),
            }
            self.check_invariants();
        }
        self.step = steps;
        self.clock.advance(Duration::from_hours(5));
        self.note("finale", "advance 5h and sweep");
        self.op_sweep();
        self.check_invariants();
        self.check(self.holders().is_empty(), || {
            "leases survived the final sweep".into()
        });
        RunReport {
            steps,
            simulated: self.clock.elapsed(),
            stats: self.stats,
        }
    }

    // -- operations --------------------------------------------------------------------

    fn op_create(&mut self) {
        let key = self.rng.random_bool(0.4).then(|| self.pick(&KEYS));
        let reuses = key.is_some_and(|key| self.model.open_with_key(key).is_some());
        if !reuses && self.model.threads.len() >= MAX_THREADS {
            return self.op_advance();
        }
        let channel = self.pick(&CHANNELS);
        let labels: Vec<&'static str> = LABELS
            .iter()
            .copied()
            .filter(|_| self.rng.random_bool(0.4))
            .collect();
        let ctx = self.write_ctx("human");
        self.create_with(&ctx, channel, labels, key);
    }

    /// Create a thread and check the store against the model: a key held by an open thread
    /// returns that thread without writing anything, otherwise a new thread opens.
    fn create_with(
        &mut self,
        ctx: &WriteContext,
        channel: &'static str,
        labels: Vec<&'static str>,
        key: Option<&'static str>,
    ) {
        let existing = key.and_then(|key| self.model.open_with_key(key).map(|t| t.number));
        let expected = existing.unwrap_or_else(|| {
            u64::try_from(self.model.threads.len())
                .unwrap()
                .checked_add(1)
                .unwrap()
        });
        let op = match (key, existing) {
            (None, _) => "create_thread",
            (Some(_), None) => "create_keyed",
            (Some(_), Some(_)) => "create_existing",
        };
        self.note(
            op,
            &format!("#{expected} in {channel} {labels:?} key={key:?}"),
        );
        let input = CreateThread {
            board: BOARD.into(),
            channel: channel.into(),
            title: format!("task {expected}"),
            labels: labels.iter().map(|l| (*l).to_owned()).collect(),
            external_key: key.map(str::to_owned),
        };
        let before = ok!(self, "cursor", self.store.cursor());
        let result = ok!(self, op, self.store.create_thread(ctx, &input));
        self.check(result.thread.number == n(expected), || {
            format!("thread number {} != {expected}", result.thread.number)
        });
        self.check(result.created == existing.is_none(), || {
            format!(
                "#{expected} created={} but model expected the opposite",
                result.created
            )
        });
        self.check(result.thread.external_key.as_deref() == key, || {
            format!(
                "#{expected} key {:?} != {key:?}",
                result.thread.external_key
            )
        });
        let after = ok!(self, "cursor", self.store.cursor());
        self.check((after > before) == result.created, || {
            format!(
                "#{expected} created={} but cursor {before} -> {after}",
                result.created
            )
        });
        if existing.is_none() {
            self.model.threads.push(ModelThread {
                number: expected,
                channel,
                labels,
                external_key: key,
                state: ThreadState::Open,
                last_epoch: 0,
                cards: 0,
                holder: None,
            });
        }
        if ctx.request_id().is_some() {
            self.retry = Some(Retry::Create(ctx.clone(), input, Box::new(result)));
        }
    }

    fn op_label(&mut self) {
        if self.model.threads.is_empty() {
            return self.op_create();
        }
        let number = self.pick(
            &self
                .model
                .threads
                .iter()
                .map(|t| t.number)
                .collect::<Vec<_>>(),
        );
        let label = self.pick(&LABELS);
        let add = !self.model.thread(number).labels.contains(&label);
        self.note("label_thread", &format!("#{number} {label} add={add}"));
        ok!(
            self,
            "label_thread",
            self.store.label_thread(
                &ctx("human"),
                &slateyard_core::LabelThread {
                    board: BOARD.into(),
                    thread: n(number),
                    label: label.into(),
                    add,
                },
            ),
        );
        let thread = self.model.thread_mut(number);
        if add {
            thread.labels.push(label);
        } else {
            thread.labels.retain(|l| *l != label);
        }
    }

    /// Pick any thread, or one whose lease is dead but not swept yet when there is one.
    fn op_cancel(&mut self) {
        let dead: Vec<u64> = self
            .holders()
            .into_iter()
            .filter(|(_, lease)| !Model::live(lease, &self.clock))
            .map(|(number, _)| number)
            .collect();
        let number = if !dead.is_empty() && self.rng.random_bool(0.5) {
            self.pick(&dead)
        } else {
            let numbers: Vec<u64> = self.model.threads.iter().map(|t| t.number).collect();
            self.pick(&numbers)
        };
        let reason = self
            .rng
            .random_bool(0.5)
            .then(|| format!("stale at step {}", self.step));
        let actor = self.pick(&ACTORS);
        let ctx = self.write_ctx(actor);
        self.cancel_with(&ctx, number, reason);
    }

    /// Cancel a thread and check the store against the model: a live lease and a done thread
    /// refuse, a dead lease expires first, and a cancelled thread stays as it is.
    fn cancel_with(&mut self, ctx: &WriteContext, number: u64, reason: Option<String>) {
        let thread = self.model.thread(number).clone();
        let held = thread
            .holder
            .as_ref()
            .is_some_and(|lease| Model::live(lease, &self.clock));
        let op = match (thread.state, &thread.holder) {
            (ThreadState::Done, _) => "cancel_done",
            (ThreadState::Cancelled, _) => "cancel_again",
            (ThreadState::Open, Some(_)) if held => "cancel_held",
            (ThreadState::Open, Some(_)) => "cancel_expired",
            (ThreadState::Open, None) => "cancel",
        };
        self.note(op, &format!("{} #{number} reason={reason:?}", ctx.actor()));
        let input = CancelThread {
            board: BOARD.into(),
            thread: n(number),
            reason,
        };
        self.new_events();
        let result = self.store.cancel_thread(ctx, &input);
        let events = self.new_events();
        if thread.state == ThreadState::Done || held {
            let code = if held {
                ErrorCode::LeaseHeld
            } else {
                ErrorCode::InvalidInput
            };
            self.expect_code(op, result, code);
            self.check(events.is_empty(), || format!("{op} wrote events"));
            return;
        }
        let cancelled = ok!(self, op, result);
        self.check(cancelled.thread.state == ThreadState::Cancelled, || {
            format!("{op} left the thread {:?}", cancelled.thread.state)
        });
        self.check(
            cancelled.expired.as_ref().map(|a| &a.attempt_id)
                == thread.holder.as_ref().map(|l| &l.proof.attempt_id),
            || format!("{op} expired {:?}", cancelled.expired),
        );
        if let Some(old) = &thread.holder {
            self.check_expiry_cleanup(old, &cancelled.effects, &events, "cancel");
            self.model
                .fates
                .insert(old.proof.attempt_id.clone(), Fate::Expired);
        }
        let reasons: Vec<_> = events
            .iter()
            .filter(|event| event.kind == "thread.cancelled")
            .map(|event| event.payload.get("reason").and_then(|r| r.as_str()))
            .collect();
        if thread.state == ThreadState::Cancelled {
            self.check(events.is_empty(), || format!("{op} wrote events"));
        } else {
            self.check(reasons == [input.reason.as_deref()], || {
                format!("{op} recorded reasons {reasons:?}")
            });
        }
        let model = self.model.thread_mut(number);
        model.state = ThreadState::Cancelled;
        model.holder = None;
        if ctx.request_id().is_some() {
            self.retry = Some(Retry::Cancel(ctx.clone(), input, Box::new(cancelled)));
        }
    }

    fn op_reopen(&mut self) {
        let closed: Vec<u64> = self
            .model
            .threads
            .iter()
            .filter(|t| t.state != ThreadState::Open)
            .map(|t| t.number)
            .collect();
        // Closed threads whose key another thread has taken over are rare, so favour them.
        let taken: Vec<u64> = closed
            .iter()
            .copied()
            .filter(|number| {
                self.model
                    .thread(*number)
                    .external_key
                    .is_some_and(|key| self.model.open_with_key(key).is_some())
            })
            .collect();
        let number = if !taken.is_empty() && self.rng.random_bool(0.3) {
            self.pick(&taken)
        } else if !closed.is_empty() && self.rng.random_bool(0.8) {
            self.pick(&closed)
        } else {
            let numbers: Vec<u64> = self.model.threads.iter().map(|t| t.number).collect();
            self.pick(&numbers)
        };
        let actor = self.pick(&ACTORS);
        let ctx = self.write_ctx(actor);
        self.reopen_with(&ctx, number);
    }

    /// Reopen a thread and check the store against the model: a closed thread opens unless
    /// another open thread carries its key, and an open thread stays as it is.
    fn reopen_with(&mut self, ctx: &WriteContext, number: u64) {
        let thread = self.model.thread(number).clone();
        let key_holder = thread
            .external_key
            .filter(|_| thread.state != ThreadState::Open)
            .and_then(|key| self.model.open_with_key(key).map(|t| t.number));
        let op = match (thread.state, key_holder) {
            (ThreadState::Open, _) => "reopen_open",
            (_, Some(_)) => "reopen_key_taken",
            (_, None) => "reopen",
        };
        self.note(op, &format!("{} #{number}", ctx.actor()));
        let input = ReopenThread {
            board: BOARD.into(),
            thread: n(number),
        };
        self.new_events();
        let result = self.store.reopen_thread(ctx, &input);
        let events = self.new_events();
        if let Some(holder) = key_holder {
            let error = self.expect_code(op, result, ErrorCode::AlreadyExists);
            let details = error.details().unwrap();
            self.check(details["holder"] == holder, || {
                format!("key holder details {details}, model #{holder}")
            });
            self.check(events.is_empty(), || format!("{op} wrote events"));
            return;
        }
        let reopened = ok!(self, op, result);
        self.check(reopened.state == ThreadState::Open, || {
            format!("{op} left the thread {:?}", reopened.state)
        });
        let logged: Vec<_> = events
            .iter()
            .map(|e| (e.kind.as_str(), e.payload["previous_state"].as_str()))
            .collect();
        if thread.state == ThreadState::Open {
            self.check(logged.is_empty(), || format!("{op} wrote {logged:?}"));
        } else {
            self.check(
                logged == [("thread.reopened", Some(thread.state.as_str()))],
                || format!("{op} wrote {logged:?}"),
            );
        }
        self.model.thread_mut(number).state = ThreadState::Open;
        if ctx.request_id().is_some() {
            self.retry = Some(Retry::Reopen(ctx.clone(), input, Box::new(reopened)));
        }
    }

    fn op_claim(&mut self, next: bool) {
        if self.model.threads.is_empty() {
            return self.op_create();
        }
        let actor = self.pick(&ACTORS);
        let ttl = self.pick(&TTLS_SECS);
        let runner = self.rng.random_bool(0.5);
        let worktree = self.rng.random_bool(0.5);
        let (thread, channel, label) = if next {
            let channel = self.rng.random_bool(0.3).then(|| self.pick(&CHANNELS));
            let label = self.rng.random_bool(0.2).then(|| self.pick(&LABELS));
            (None, channel, label)
        } else {
            let numbers: Vec<u64> = self.model.threads.iter().map(|t| t.number).collect();
            (Some(self.pick(&numbers)), None, None)
        };
        let input = ClaimThread {
            board: BOARD.into(),
            thread: thread.map(n),
            channel: channel.map(str::to_owned),
            label: label.map(str::to_owned),
            ttl_secs: Some(ttl),
            worktree,
            runner: if runner {
                RunnerKind::Tmux
            } else {
                RunnerKind::None
            },
            ..ClaimThread::default()
        };
        self.note(
            if next { "claim_next" } else { "claim" }, &format!("{actor} thread={thread:?} channel={channel:?} label={label:?} ttl={ttl} runner={runner}"),);
        let ctx = self.write_ctx(actor);
        self.claim_with(&ctx, &input, actor);
    }

    /// Run a claim and check it against the model.
    fn claim_with(&mut self, ctx: &WriteContext, input: &ClaimThread, actor: &str) {
        let target = input.thread.map(ThreadNumber::get).or_else(|| {
            self.model.next_claimable(
                input.channel.as_deref(),
                input.label.as_deref(),
                &self.clock,
            )
        });
        let result = self.store.claim_thread(ctx, input);
        let Some(number) = target else {
            self.expect_code("claim --next", result, ErrorCode::NotFound);
            return;
        };
        let thread = self.model.thread(number).clone();
        if thread.state != ThreadState::Open {
            self.expect_code("claim of closed thread", result, ErrorCode::InvalidInput);
            return;
        }
        if let Some(holder) = thread
            .holder
            .as_ref()
            .filter(|l| Model::live(l, &self.clock))
        {
            let error = self.expect_code("claim of held thread", result, ErrorCode::LeaseHeld);
            let details = error.details().unwrap();
            self.check(details["holder"] == holder.proof.actor.as_str(), || {
                format!("holder details {details}")
            });
            return;
        }
        let claimed = ok!(self, "claim", result);
        self.apply_claim(&claimed, number, input, actor);
        if ctx.request_id().is_some() {
            self.retry = Some(Retry::Claim(ctx.clone(), input.clone(), Box::new(claimed)));
        }
    }

    fn apply_claim(&mut self, claimed: &Claimed, number: u64, input: &ClaimThread, actor: &str) {
        let thread = self.model.thread(number).clone();
        let ttl = input.ttl_secs.unwrap();
        self.check(claimed.thread == n(number), || {
            format!("claimed {} expected {number}", claimed.thread)
        });
        self.check(claimed.actor == actor, || "claimant mismatch".into());
        self.check(
            claimed.proof.epoch.get() == thread.last_epoch.checked_add(1).unwrap(),
            || format!("epoch {} after {}", claimed.proof.epoch, thread.last_epoch),
        );
        self.check(claimed.remaining_ms == secs_to_ms(ttl), || {
            "remaining_ms != ttl".into()
        });
        self.check(claimed.proof.instance_id == self.model.instance_id, || {
            "proof instance mismatch".into()
        });
        let events = self.new_events();
        match (&thread.holder, &claimed.took_over) {
            (Some(old), Some(took)) => {
                self.check(took.attempt_id == old.proof.attempt_id, || {
                    "took over the wrong attempt".into()
                });
                self.check(took.disposition == AttemptDisposition::Expired, || {
                    "takeover must expire".into()
                });
                self.check_expiry_cleanup(old, &claimed.effects, &events, "takeover");
                self.model
                    .fates
                    .insert(old.proof.attempt_id.clone(), Fate::Expired);
            }
            (None, None) => {}
            (old, took) => self.fail(&format!("takeover mismatch: model {old:?} store {took:?}")),
        }
        let new_attempt = &claimed.proof.attempt_id;
        let provision = claimed
            .effects
            .iter()
            .any(|e| e.kind == EffectKind::WorktreeProvision && &e.attempt_id == new_attempt);
        let start = claimed
            .effects
            .iter()
            .any(|e| e.kind == EffectKind::RunnerStart && &e.attempt_id == new_attempt);
        self.check(provision == input.worktree, || {
            "worktree intent mismatch".into()
        });
        let runner = !matches!(input.runner, RunnerKind::None);
        self.check(start == runner, || "runner intent mismatch".into());
        self.check(
            events
                .iter()
                .any(|e| e.kind == "lease.claimed" && e.entity_id == new_attempt.as_str()),
            || "missing lease.claimed".into(),
        );
        let deadline_ns = self
            .clock
            .monotonic_ns()
            .checked_add(secs_to_ns(ttl))
            .unwrap();
        let clock_id = self.clock.clock_id();
        let model_thread = self.model.thread_mut(number);
        model_thread.last_epoch = claimed.proof.epoch.get();
        model_thread.holder = Some(Lease {
            proof: claimed.proof.clone(),
            clock_id,
            deadline_ns,
            ttl_secs: ttl,
            runner,
        });
        self.model.fates.insert(new_attempt.clone(), Fate::Active);
        self.issued.push(claimed.proof.clone());
    }

    /// The unified expiry transition must emit `lease.expired` and a runner stop if needed.
    fn check_expiry_cleanup(
        &self,
        old: &Lease,
        effects: &[slateyard_model::EffectIntent],
        events: &[BoardEvent],
        cause: &str,
    ) {
        let id = &old.proof.attempt_id;
        let stops = effects
            .iter()
            .filter(|e| e.kind == EffectKind::RunnerStop && &e.attempt_id == id)
            .count();
        self.check(stops == usize::from(old.runner), || {
            format!("attempt {id}: {stops} runner stops, runner={}", old.runner)
        });
        self.check(
            events.iter().any(|e| {
                e.kind == "lease.expired"
                    && e.entity_id == id.as_str()
                    && e.payload["cause"] == cause
            }),
            || format!("missing lease.expired ({cause}) for {id}"),
        );
    }

    fn holder_threads(&self) -> Vec<u64> {
        self.holders()
            .into_iter()
            .map(|(number, _)| number)
            .collect()
    }

    fn op_post_progress(&mut self) {
        let holders = self.holder_threads();
        if holders.is_empty() {
            return self.op_post_unguarded();
        }
        let number = self.pick(&holders);
        let proof = self
            .model
            .thread(number)
            .holder
            .as_ref()
            .unwrap()
            .proof
            .clone();
        let wrong_actor = self.rng.random_bool(0.1);
        self.post_with_proof(&proof, wrong_actor, "post_progress");
    }

    fn op_post_stale(&mut self) {
        if self.issued.is_empty() {
            return self.op_post_unguarded();
        }
        let proof = self.issued[self.rng.random_range(0..self.issued.len())].clone();
        self.post_with_proof(&proof, false, "post_stale");
    }

    fn post_with_proof(&mut self, proof: &LeaseProof, wrong_actor: bool, op: &'static str) {
        let card_type = self.pick(&PROGRESS);
        let actor = if wrong_actor {
            ACTORS.iter().copied().find(|a| *a != proof.actor).unwrap()
        } else {
            proof.actor.as_str()
        }
        .to_owned();
        self.note(
            op,
            &format!(
                "{actor} {card_type} on #{} epoch {}",
                proof.thread_number, proof.epoch
            ),
        );
        if proof.thread_number.get() > u64::try_from(self.model.threads.len()).unwrap() {
            // Thread vanished in a restore; the proof is from another instance anyway.
            let result = self.store.renew_lease(
                &ctx(&proof.actor),
                &RenewLease {
                    board: BOARD.into(),
                    thread: proof.thread_number,
                    proof: proof.clone(),
                    ttl_secs: None,
                },
            );
            self.expect_code(
                "proof for restored-away thread",
                result,
                ErrorCode::NotFound,
            );
            return;
        }
        let data = match card_type {
            "status" => json!({"state": format!("step {}", self.step)}),
            "result" => json!({"commit": format!("c{}", self.step), "tests_passed": 1}),
            _ => json!({"summary": format!("handoff {}", self.step)}),
        };
        let input = PostCard {
            board: BOARD.into(),
            thread: proof.thread_number,
            card_type: card_type.into(),
            data,
            proof: Some(proof.clone()),
        };
        let ctx = self.write_ctx(&actor);
        let result = self.store.post_card(&ctx, &input);
        if wrong_actor {
            self.expect_code(
                "post with another actor's proof",
                result,
                ErrorCode::LeaseStale,
            );
            return;
        }
        if let Err(code) = self.model.check_proof(proof, &self.clock) {
            self.expect_code("post with dead proof", result, code);
        } else {
            let posted = ok!(self, "post with live proof", result);
            self.check(posted.renewed, || "live progress post must renew".into());
            let number = proof.thread_number.get();
            let ttl = self.model.thread(number).holder.as_ref().unwrap().ttl_secs;
            self.check(posted.remaining_ms == Some(secs_to_ms(ttl)), || {
                "renewal remaining mismatch".into()
            });
            let deadline = self
                .clock
                .monotonic_ns()
                .checked_add(secs_to_ns(ttl))
                .unwrap();
            let thread = self.model.thread_mut(number);
            thread.cards = thread.cards.checked_add(1).unwrap();
            thread.holder.as_mut().unwrap().deadline_ns = deadline;
            if ctx.request_id().is_some() {
                self.retry = Some(Retry::Post(ctx, input, Box::new(posted)));
            }
        }
    }

    fn op_post_unguarded(&mut self) {
        if self.model.threads.is_empty() {
            return self.op_create();
        }
        let numbers: Vec<u64> = self.model.threads.iter().map(|t| t.number).collect();
        let number = self.pick(&numbers);
        let actor = self.pick(&ACTORS);
        let card_type = self.pick(&["note", "question"]);
        self.note(
            "post_unguarded",
            &format!("{actor} {card_type} on #{number}"),
        );
        let progress_without_proof = self.rng.random_bool(0.1);
        if progress_without_proof {
            let result = self.store.post_card(
                &ctx(actor),
                &PostCard {
                    board: BOARD.into(),
                    thread: n(number),
                    card_type: "status".into(),
                    data: json!({"state": "x"}),
                    proof: None,
                },
            );
            self.expect_code(
                "progress post without proof",
                result,
                ErrorCode::InvalidInput,
            );
            return;
        }
        let posted = ok!(
            self,
            "unguarded post",
            self.store.post_card(
                &ctx(actor),
                &PostCard {
                    board: BOARD.into(),
                    thread: n(number),
                    card_type: card_type.into(),
                    data: json!({"text": "hi"}),
                    proof: None,
                },
            ),
        );
        self.check(!posted.renewed && posted.card.attempt_id.is_none(), || {
            "unguarded post touched a lease".into()
        });
        let thread = self.model.thread_mut(number);
        thread.cards = thread.cards.checked_add(1).unwrap();
    }

    fn op_renew(&mut self) {
        let holders = self.holder_threads();
        let proof = if !holders.is_empty() && self.rng.random_bool(0.75) {
            let number = self.pick(&holders);
            self.model
                .thread(number)
                .holder
                .as_ref()
                .unwrap()
                .proof
                .clone()
        } else if let Some(proof) = (!self.issued.is_empty())
            .then(|| self.issued[self.rng.random_range(0..self.issued.len())].clone())
        {
            proof
        } else {
            return self.op_advance();
        };
        let ttl = self.rng.random_bool(0.3).then(|| self.pick(&TTLS_SECS));
        self.note(
            "renew",
            &format!(
                "{} #{} epoch {} ttl={ttl:?}",
                proof.actor, proof.thread_number, proof.epoch
            ),
        );
        let input = RenewLease {
            board: BOARD.into(),
            thread: proof.thread_number,
            proof: proof.clone(),
            ttl_secs: ttl,
        };
        let ctx = self.write_ctx(&proof.actor);
        self.renew_with(&ctx, &input);
    }

    fn renew_with(&mut self, ctx: &WriteContext, input: &RenewLease) {
        let proof = &input.proof;
        if proof.thread_number.get() > u64::try_from(self.model.threads.len()).unwrap() {
            let result = self.store.renew_lease(ctx, input);
            self.expect_code("renew on restored-away thread", result, ErrorCode::NotFound);
            return;
        }
        let result = self.store.renew_lease(ctx, input);
        if let Err(code) = self.model.check_proof(proof, &self.clock) {
            self.expect_code("renew with dead proof", result, code);
        } else {
            let renewed = ok!(self, "renew", result);
            let number = proof.thread_number.get();
            let ttl = input
                .ttl_secs
                .unwrap_or_else(|| self.model.thread(number).holder.as_ref().unwrap().ttl_secs);
            self.check(renewed.remaining_ms == secs_to_ms(ttl), || {
                "renew remaining mismatch".into()
            });
            let deadline = self
                .clock
                .monotonic_ns()
                .checked_add(secs_to_ns(ttl))
                .unwrap();
            let holder = self.model.thread_mut(number).holder.as_mut().unwrap();
            holder.deadline_ns = deadline;
            holder.ttl_secs = ttl;
            if ctx.request_id().is_some() {
                self.retry = Some(Retry::Renew(ctx.clone(), input.clone(), renewed));
            }
        }
    }

    fn op_release(&mut self) {
        let holders = self.holder_threads();
        let proof = if !holders.is_empty() && self.rng.random_bool(0.8) {
            let number = self.pick(&holders);
            self.model
                .thread(number)
                .holder
                .as_ref()
                .unwrap()
                .proof
                .clone()
        } else if let Some(proof) = (!self.issued.is_empty())
            .then(|| self.issued[self.rng.random_range(0..self.issued.len())].clone())
        {
            proof
        } else {
            return self.op_advance();
        };
        let done = self.rng.random_bool(0.3);
        let keep_session = self.rng.random_bool(0.3);
        self.release_with(&proof, done, keep_session);
    }

    fn release_with(&mut self, proof: &LeaseProof, done: bool, keep_session: bool) {
        self.note(
            "release",
            &format!(
                "{} #{} epoch {} done={done} keep={keep_session}",
                proof.actor, proof.thread_number, proof.epoch
            ),
        );
        let input = ReleaseLease {
            board: BOARD.into(),
            thread: proof.thread_number,
            proof: proof.clone(),
            done,
            keep_session,
        };
        let ctx = self.write_ctx(&proof.actor);
        let result = self.store.release_lease(&ctx, &input);
        if proof.thread_number.get() > u64::try_from(self.model.threads.len()).unwrap() {
            self.expect_code(
                "release on restored-away thread",
                result,
                ErrorCode::NotFound,
            );
            return;
        }
        if let Err(code) = self.model.check_proof(proof, &self.clock) {
            self.expect_code("release with dead proof", result, code);
        } else {
            let released = ok!(self, "release", result);
            let number = proof.thread_number.get();
            let lease = self.model.thread_mut(number).holder.take().unwrap();
            let stops = released
                .effects
                .iter()
                .filter(|e| e.kind == EffectKind::RunnerStop)
                .count();
            self.check(stops == usize::from(lease.runner && !keep_session), || {
                "release runner stop mismatch".into()
            });
            let thread = self.model.thread_mut(number);
            if done {
                thread.state = ThreadState::Done;
            }
            let state = thread.state;
            self.check(released.state == state, || "release state mismatch".into());
            self.model.fates.insert(
                proof.attempt_id.clone(),
                if done {
                    Fate::Completed
                } else {
                    Fate::Released
                },
            );
        }
    }

    fn op_sweep(&mut self) {
        let dead: Vec<(u64, Lease)> = self
            .holders()
            .into_iter()
            .filter(|(_, l)| !Model::live(l, &self.clock))
            .collect();
        self.note("sweep", &format!("{} expected", dead.len()));
        let report = ok!(self, "sweep_expired", self.store.sweep_expired());
        let expected: BTreeSet<_> = dead
            .iter()
            .map(|(_, l)| l.proof.attempt_id.clone())
            .collect();
        let actual: BTreeSet<_> = report
            .expired
            .iter()
            .map(|a| a.attempt_id.clone())
            .collect();
        self.check(expected == actual, || {
            format!("sweep expired {actual:?}, model expected {expected:?}")
        });
        let events = self.new_events();
        for (number, lease) in dead {
            self.check_expiry_cleanup(&lease, &report.effects, &events, "sweep");
            self.model.thread_mut(number).holder = None;
            self.model
                .fates
                .insert(lease.proof.attempt_id.clone(), Fate::Expired);
        }
    }

    fn op_advance(&mut self) {
        let secs = self.rng.random_range(1..=90_u64);
        let jitter = self.rng.random_range(0..1_000_000_u64);
        self.note("advance", &format!("{secs}s + {jitter}ns"));
        self.clock
            .advance_ns(secs_to_ns(secs).checked_add(jitter).unwrap());
    }

    fn op_suspend(&mut self) {
        let mins = self.rng.random_range(10..=90_u64);
        self.note("suspend", &format!("{mins} min"));
        self.clock.advance(Duration::from_mins(mins));
    }

    fn op_wall_jump(&mut self) {
        let delta = self.rng.random_range(-7_200_000..=7_200_000_i64);
        self.note("wall_jump", &format!("{delta} ms"));
        self.clock.jump_wall_clock(delta);
    }

    /// Renew versus takeover exactly at (or one nanosecond before) the deadline.
    fn op_deadline_race(&mut self) {
        let live: Vec<(u64, Lease)> = self
            .holders()
            .into_iter()
            .filter(|(_, l)| Model::live(l, &self.clock))
            .collect();
        if live.is_empty() {
            return self.op_claim(false);
        }
        let (number, lease) = live[self.rng.random_range(0..live.len())].clone();
        let exact = self.rng.random_bool(0.7);
        let mut gap = lease
            .deadline_ns
            .checked_sub(self.clock.monotonic_ns())
            .unwrap();
        if !exact {
            gap = gap.checked_sub(1).unwrap();
        }
        self.note(
            "deadline_race",
            &format!("#{number} holder {} exact={exact}", lease.proof.actor),
        );
        self.clock.advance_ns(gap);
        let renew = RenewLease {
            board: BOARD.into(),
            thread: n(number),
            proof: lease.proof.clone(),
            ttl_secs: None,
        };
        let holder_ctx = ctx(&lease.proof.actor);
        self.renew_with(&holder_ctx, &renew);
        let challenger = ACTORS
            .iter()
            .copied()
            .find(|a| *a != lease.proof.actor)
            .unwrap();
        let input = ClaimThread {
            board: BOARD.into(),
            thread: Some(n(number)),
            ttl_secs: Some(self.pick(&TTLS_SECS)),
            runner: RunnerKind::Tmux,
            ..ClaimThread::default()
        };
        self.claim_with(&ctx(challenger), &input, challenger);
        if exact {
            let now_holder = self
                .model
                .thread(number)
                .holder
                .as_ref()
                .map(|l| l.proof.actor.clone());
            self.check(now_holder.as_deref() == Some(challenger), || {
                "exact-deadline takeover must win".into()
            });
        }
    }

    /// Replay the last receipted request, identically or with changed arguments.
    fn op_retry(&mut self, conflicting: bool) {
        let Some(retry) = self.retry.clone() else {
            return self.op_advance();
        };
        self.clock
            .advance(Duration::from_secs(self.rng.random_range(1..=30_u64)));
        match retry {
            Retry::Claim(ctx, mut input, saved) => {
                self.note("retry_claim", &format!("conflicting={conflicting}"));
                if conflicting {
                    let other = TTLS_SECS
                        .iter()
                        .copied()
                        .find(|t| Some(*t) != input.ttl_secs)
                        .unwrap();
                    input.ttl_secs = Some(other);
                    let result = self.store.claim_thread(&ctx, &input);
                    self.expect_code(
                        "conflicting claim retry",
                        result,
                        ErrorCode::RequestConflict,
                    );
                } else {
                    let replay = ok!(self, "claim retry", self.store.claim_thread(&ctx, &input));
                    self.check(replay == *saved, || {
                        "claim retry returned a different response".into()
                    });
                }
            }
            Retry::Renew(ctx, mut input, saved) => {
                self.note("retry_renew", &format!("conflicting={conflicting}"));
                if conflicting {
                    let other = TTLS_SECS
                        .iter()
                        .copied()
                        .find(|t| Some(*t) != input.ttl_secs)
                        .unwrap();
                    input.ttl_secs = Some(other);
                    let result = self.store.renew_lease(&ctx, &input);
                    self.expect_code(
                        "conflicting renew retry",
                        result,
                        ErrorCode::RequestConflict,
                    );
                } else {
                    let replay = ok!(self, "renew retry", self.store.renew_lease(&ctx, &input));
                    self.check(replay == saved, || {
                        "renew retry returned a different response".into()
                    });
                }
            }
            Retry::Post(ctx, mut input, saved) => {
                self.note("retry_post", &format!("conflicting={conflicting}"));
                if conflicting {
                    input.data =
                        json!({"state": "changed", "commit": "changed", "summary": "changed"});
                    let result = self.store.post_card(&ctx, &input);
                    self.expect_code("conflicting post retry", result, ErrorCode::RequestConflict);
                } else {
                    let replay = ok!(self, "post retry", self.store.post_card(&ctx, &input));
                    self.check(replay == *saved, || {
                        "post retry returned a different response".into()
                    });
                }
            }
            Retry::Create(ctx, mut input, saved) => {
                self.note("retry_create", &format!("conflicting={conflicting}"));
                if conflicting {
                    input.title.push_str(" (changed)");
                    let result = self.store.create_thread(&ctx, &input);
                    self.expect_code(
                        "conflicting create retry",
                        result,
                        ErrorCode::RequestConflict,
                    );
                } else {
                    // The saved receipt comes back even if the thread was since closed.
                    let replay = ok!(self, "create retry", self.store.create_thread(&ctx, &input));
                    self.check(replay == *saved, || {
                        "create retry returned a different response".into()
                    });
                }
            }
            Retry::Cancel(ctx, input, saved) => {
                self.retry_cancel(&ctx, input, &saved, conflicting);
            }
            Retry::Reopen(ctx, input, saved) => {
                self.retry_reopen(&ctx, input, &saved, conflicting);
            }
        }
        // Invariants then confirm no deadline moved and no card or attempt was added.
    }

    fn retry_cancel(
        &mut self,
        ctx: &WriteContext,
        mut input: CancelThread,
        saved: &Cancelled,
        conflicting: bool,
    ) {
        self.note("retry_cancel", &format!("conflicting={conflicting}"));
        if conflicting {
            input.reason = Some("changed".into());
            let result = self.store.cancel_thread(ctx, &input);
            self.expect_code(
                "conflicting cancel retry",
                result,
                ErrorCode::RequestConflict,
            );
        } else {
            // The invariants then confirm a since reopened thread stays open.
            let replay = ok!(self, "cancel retry", self.store.cancel_thread(ctx, &input));
            self.check(replay == *saved, || {
                "cancel retry returned a different response".into()
            });
        }
    }

    fn retry_reopen(
        &mut self,
        ctx: &WriteContext,
        mut input: ReopenThread,
        saved: &Thread,
        conflicting: bool,
    ) {
        self.note("retry_reopen", &format!("conflicting={conflicting}"));
        if conflicting {
            input.thread = n(input.thread.get().checked_add(1).unwrap());
            let result = self.store.reopen_thread(ctx, &input);
            self.expect_code(
                "conflicting reopen retry",
                result,
                ErrorCode::RequestConflict,
            );
        } else {
            let replay = ok!(self, "reopen retry", self.store.reopen_thread(ctx, &input));
            self.check(replay == *saved, || {
                "reopen retry returned a different response".into()
            });
        }
    }

    fn reconcile_and_check(&mut self) {
        let current = self.clock.clock_id();
        let stale: Vec<(u64, Lease)> = self
            .holders()
            .into_iter()
            .filter(|(_, l)| l.clock_id != current)
            .collect();
        let report = ok!(
            self,
            "reconcile_on_startup",
            self.store.reconcile_on_startup()
        );
        let expected: BTreeSet<_> = stale
            .iter()
            .map(|(_, l)| l.proof.attempt_id.clone())
            .collect();
        let actual: BTreeSet<_> = report
            .invalidated
            .iter()
            .map(|a| a.attempt_id.clone())
            .collect();
        self.check(expected == actual, || {
            format!("reconcile invalidated {actual:?}, expected {expected:?}")
        });
        let stops = report
            .effects
            .iter()
            .filter(|e| e.kind == EffectKind::RunnerStop)
            .count();
        let runners = stale.iter().filter(|(_, l)| l.runner).count();
        self.check(stops == runners, || {
            "reconcile runner stops mismatch".into()
        });
        let events = self.new_events();
        let invalidated = events
            .iter()
            .filter(|e| e.kind == "lease.invalidated")
            .count();
        self.check(invalidated == stale.len(), || {
            "missing lease.invalidated events".into()
        });
        for (number, lease) in stale {
            self.model.thread_mut(number).holder = None;
            self.model
                .fates
                .insert(lease.proof.attempt_id, Fate::Invalidated);
        }
    }

    fn op_reboot(&mut self) {
        let downtime = Duration::from_secs(self.rng.random_range(5..=10_800_u64));
        let reconcile = self.rng.random_bool(0.5);
        self.note(
            "reboot",
            &format!("downtime {downtime:?} reconcile={reconcile}"),
        );
        self.clock.reboot(downtime);
        self.reopen(self.db_path.clone());
        if reconcile {
            self.reconcile_and_check();
        }
    }

    fn op_restart(&mut self) {
        self.note("restart", "daemon restart within the same boot");
        self.reopen(self.db_path.clone());
        self.reconcile_and_check();
    }

    fn op_backup(&mut self) {
        if self.backups.len() >= MAX_BACKUPS {
            return self.op_advance();
        }
        let path = self
            .dir
            .path()
            .join(format!("backup-{}.db", self.backups.len()));
        self.note("backup", &path.display().to_string());
        ok!(self, "backup_to", self.store.backup_to(&path));
        self.backups.push((path, self.model.clone()));
    }

    fn op_restore(&mut self) {
        if self.backups.is_empty() {
            return self.op_backup();
        }
        let index = self.rng.random_range(0..self.backups.len());
        let (backup, snapshot) = self.backups[index].clone();
        self.counter = self.counter.checked_add(1).unwrap();
        let restored = self
            .dir
            .path()
            .join(format!("restored-{}.db", self.counter));
        self.note(
            "restore",
            &format!("{} -> {}", backup.display(), restored.display()),
        );
        std::fs::copy(&backup, &restored).unwrap();
        self.reopen(restored);
        let report = ok!(
            self,
            "rotate_instance_after_restore",
            self.store.rotate_instance_after_restore(),
        );
        self.check(report.previous_instance_id == snapshot.instance_id, || {
            "restored identity mismatch".into()
        });
        self.check(report.instance_id != snapshot.instance_id, || {
            "identity did not rotate".into()
        });
        let expected: BTreeSet<_> = snapshot
            .threads
            .iter()
            .filter_map(|t| t.holder.as_ref().map(|l| l.proof.attempt_id.clone()))
            .collect();
        let actual: BTreeSet<_> = report
            .invalidated
            .iter()
            .map(|a| a.attempt_id.clone())
            .collect();
        self.check(expected == actual, || {
            format!("restore invalidated {actual:?}, expected {expected:?}")
        });
        self.check(
            report
                .unresolved
                .iter()
                .all(|e| e.status == EffectStatus::Unresolved),
            || "unresolved status".into(),
        );
        self.model = snapshot;
        self.model.instance_id = report.instance_id.clone();
        for thread in &mut self.model.threads {
            if let Some(lease) = thread.holder.take() {
                self.model
                    .fates
                    .insert(lease.proof.attempt_id, Fate::Invalidated);
            }
        }
        let open = ok!(
            self,
            "list_open_effects",
            self.store.list_open_effects(None)
        );
        let fresh: BTreeSet<_> = report.effects.iter().map(|e| e.id.clone()).collect();
        self.check(
            open.iter()
                .all(|e| e.status == EffectStatus::Unresolved || fresh.contains(&e.id)),
            || "pending intents survived a restore".into(),
        );
        self.cursor = ok!(self, "cursor", self.store.cursor());
        self.epoch_floor.clear();
        self.retry = None;
        // Every proof issued before the restore, live or not, is now stale.
        let samples = self.issued.len().min(6);
        for _ in 0..samples {
            let proof = self.issued[self.rng.random_range(0..self.issued.len())].clone();
            let result = self.store.renew_lease(
                &ctx(&proof.actor),
                &RenewLease {
                    board: BOARD.into(),
                    thread: proof.thread_number,
                    proof: proof.clone(),
                    ttl_secs: None,
                },
            );
            let expected =
                if proof.thread_number.get() > u64::try_from(self.model.threads.len()).unwrap() {
                    ErrorCode::NotFound
                } else {
                    ErrorCode::LeaseStale
                };
            self.expect_code("pre-restore proof", result, expected);
        }
    }

    // -- invariants --------------------------------------------------------------------

    fn check_invariants(&mut self) {
        self.new_events();
        for key in KEYS {
            let open = ok!(
                self,
                "list_threads by key",
                self.store.list_threads(
                    BOARD,
                    &ThreadFilter {
                        state: Some(ThreadState::Open),
                        external_key: Some(key.to_owned()),
                        ..ThreadFilter::default()
                    }
                ),
            );
            self.check(open.threads.len() <= 1, || {
                format!("{} open threads share key {key}", open.threads.len())
            });
        }
        let now = self.clock.monotonic_ns();
        let listed = ok!(
            self,
            "list_threads",
            self.store.list_threads(BOARD, &ThreadFilter::default()),
        );
        self.check(listed.threads.len() == self.model.threads.len(), || {
            "thread count mismatch".into()
        });
        for (thread, model) in listed.threads.iter().zip(self.model.threads.clone()) {
            let number = model.number;
            self.check(thread.number == n(number), || {
                "thread order mismatch".into()
            });
            self.check(thread.state == model.state, || {
                format!("#{number} state {:?} vs {:?}", thread.state, model.state)
            });
            self.check(thread.external_key.as_deref() == model.external_key, || {
                format!(
                    "#{number} key {:?} vs {:?}",
                    thread.external_key, model.external_key
                )
            });
            self.check(thread.last_epoch.get() == model.last_epoch, || {
                format!(
                    "#{number} epoch {} vs model {}",
                    thread.last_epoch, model.last_epoch
                )
            });
            let floor = self.epoch_floor.entry(number).or_default();
            let monotonic = thread.last_epoch.get() >= *floor;
            *floor = thread.last_epoch.get();
            self.check(monotonic, || format!("#{number} epoch went backwards"));

            let live = model
                .holder
                .as_ref()
                .filter(|l| Model::live(l, &self.clock));
            match (&thread.active_lease, live) {
                (None, None) => {}
                (Some(summary), Some(lease)) => {
                    self.check(summary.attempt_id == lease.proof.attempt_id, || {
                        format!("#{number} live attempt mismatch")
                    });
                    self.check(
                        summary.actor == lease.proof.actor && summary.epoch == lease.proof.epoch,
                        || format!("#{number} live holder mismatch"),
                    );
                    let remaining = lease.deadline_ns.checked_sub(now).unwrap() / 1_000_000;
                    self.check(summary.remaining_ms == remaining, || {
                        format!("#{number} remaining_ms mismatch")
                    });
                }
                (store, model) => self.fail(&format!(
                    "#{number} live lease: store {store:?}, model {model:?}"
                )),
            }

            self.check_thread_detail(&model, thread.last_epoch);
        }
    }

    /// Attempt history, cards, and grants of one thread must match the model.
    fn check_thread_detail(&self, model: &ModelThread, last_epoch: slateyard_model::Epoch) {
        let number = model.number;
        let detail = ok!(self, "get_thread", self.store.get_thread(BOARD, n(number)));
        self.check(detail.cards.len() == model.cards, || {
            format!(
                "#{number} has {} cards, model {}",
                detail.cards.len(),
                model.cards
            )
        });
        self.check(
            detail.attempts.windows(2).all(|w| w[0].epoch < w[1].epoch),
            || format!("#{number} attempt epochs not strictly increasing"),
        );
        self.check(
            detail.attempts.last().is_none_or(|a| a.epoch == last_epoch),
            || format!("#{number} last attempt epoch != last_epoch"),
        );
        let active: Vec<_> = detail
            .attempts
            .iter()
            .filter(|a| a.disposition == AttemptDisposition::Active)
            .collect();
        self.check(active.len() <= 1, || {
            format!("#{number} has {} active attempts", active.len())
        });
        self.check(
            detail.thread.state == ThreadState::Open || active.is_empty(),
            || format!("closed thread #{number} has an active attempt"),
        );
        match (active.first(), &model.holder) {
            (None, None) => {}
            (Some(attempt), Some(lease)) => {
                self.check(attempt.attempt_id == lease.proof.attempt_id, || {
                    format!("#{number} active attempt mismatch")
                });
                self.check(attempt.deadline_ns == lease.deadline_ns, || {
                    format!(
                        "#{number} deadline {} vs model {} (re-renewed?)",
                        attempt.deadline_ns, lease.deadline_ns
                    )
                });
            }
            (store, model) => self.fail(&format!(
                "#{number} active attempt: store {store:?}, model {model:?}"
            )),
        }
        for attempt in &detail.attempts {
            let fate = self.model.fates.get(&attempt.attempt_id).copied();
            self.check(fate.is_some_and(|f| f.matches(attempt.disposition)), || {
                format!(
                    "#{number} attempt {} is {:?}, model {fate:?}",
                    attempt.attempt_id, attempt.disposition
                )
            });
            self.check(
                (attempt.disposition == AttemptDisposition::Active)
                    == attempt.grant_revoked_at_ms.is_none(),
                || {
                    format!(
                        "#{number} grant revocation mismatch for {}",
                        attempt.attempt_id
                    )
                },
            );
        }
    }
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok().map(|raw| raw.parse().unwrap())
}

fn seeds() -> Vec<u64> {
    if let Some(seed) = env_u64("SLATEYARD_SIM_SEED") {
        return vec![seed];
    }
    let extra = env_u64("SLATEYARD_SIM_EXTRA_SEEDS").unwrap_or(0);
    let mut seeds = DEFAULT_SEEDS.to_vec();
    let mut rng = StdRng::seed_from_u64(0x5EED);
    seeds.extend((0..extra).map(|_| rng.random::<u64>()));
    seeds
}

#[test]
fn lease_state_machine_matches_reference_model() {
    let steps =
        env_u64("SLATEYARD_SIM_STEPS").map_or(DEFAULT_STEPS, |s| usize::try_from(s).unwrap());
    let started = Instant::now();
    let mut totals: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut simulated = Duration::ZERO;
    let seeds = seeds();
    for &seed in &seeds {
        let report = Sim::new(seed).run(steps);
        simulated += report.simulated;
        for (op, count) in report.stats {
            *totals.entry(op).or_default() += count;
        }
        eprintln!(
            "seed {seed}: {} steps, {:.1} simulated hours",
            report.steps,
            report.simulated.as_secs_f64() / 3_600.0
        );
    }
    eprintln!(
        "simulation: {} seeds x {steps} steps, {:.1} simulated hours, {:?} wall time",
        seeds.len(),
        simulated.as_secs_f64() / 3_600.0,
        started.elapsed()
    );
    eprintln!("operations: {totals:?}");
    for op in [
        "create_keyed",
        "create_existing",
        "retry_create",
        "claim",
        "claim_next",
        "post_progress",
        "post_stale",
        "renew",
        "release",
        "sweep",
        "deadline_race",
        "reboot",
        "restore",
        "cancel",
        "cancel_again",
        "cancel_done",
        "cancel_held",
        "cancel_expired",
        "reopen",
        "reopen_open",
        "reopen_key_taken",
        "retry_cancel",
        "retry_reopen",
    ] {
        if seeds.len() >= DEFAULT_SEEDS.len() {
            assert!(
                totals.get(op).copied().unwrap_or(0) > 0,
                "operation {op} never ran"
            );
        }
    }
}

/// Regression: renew at exactly the deadline loses to a takeover, and the old holder's
/// proof stays rejected afterwards.
#[test]
fn exact_deadline_race_is_deterministic() {
    let mut sim = Sim::new(99);
    sim.op_create();
    let input = ClaimThread {
        board: BOARD.into(),
        thread: Some(n(1)),
        ttl_secs: Some(120),
        runner: RunnerKind::Tmux,
        ..ClaimThread::default()
    };
    sim.claim_with(&ctx("claude-1"), &input, "claude-1");
    let lease = sim.model.thread(1).holder.clone().unwrap();
    sim.clock.advance_ns(
        lease
            .deadline_ns
            .checked_sub(sim.clock.monotonic_ns())
            .unwrap(),
    );
    let renew = RenewLease {
        board: BOARD.into(),
        thread: n(1),
        proof: lease.proof.clone(),
        ttl_secs: None,
    };
    sim.renew_with(&ctx("claude-1"), &renew);
    sim.claim_with(&ctx("codex-2"), &input, "codex-2");
    sim.check_invariants();
    assert_eq!(
        sim.model.thread(1).holder.as_ref().unwrap().proof.actor,
        "codex-2"
    );
    assert_eq!(
        sim.model.check_proof(&lease.proof, &sim.clock),
        Err(ErrorCode::LeaseExpired)
    );
}

/// A keyed create returns the open thread with that key, and once that thread is done the
/// same key opens a new one. Request-ID retries replay the saved result either way.
#[test]
fn external_key_create_or_get_and_reuse_after_done_is_deterministic() {
    let mut sim = Sim::new(7_007);
    let key = KEYS[0];
    sim.create_with(&ctx("human"), "general", vec!["api"], Some(key));
    sim.create_with(
        &support::ctx_req("human", "weekly-1"),
        "backend",
        Vec::new(),
        Some(key),
    );
    sim.create_with(&ctx("human"), "general", Vec::new(), None);
    sim.check_invariants();
    assert_eq!(
        sim.model.threads.len(),
        2,
        "the second keyed create reused #1"
    );

    let input = ClaimThread {
        board: BOARD.into(),
        thread: Some(n(1)),
        ttl_secs: Some(300),
        ..ClaimThread::default()
    };
    sim.claim_with(&ctx("claude-1"), &input, "claude-1");
    let proof = sim.model.thread(1).holder.clone().unwrap().proof;
    sim.release_with(&proof, true, false);
    assert_eq!(sim.model.thread(1).state, ThreadState::Done);

    sim.create_with(&ctx("human"), "general", Vec::new(), Some(key));
    sim.check_invariants();
    assert_eq!(sim.model.threads.len(), 3, "a done thread frees its key");
    assert_eq!(sim.model.open_with_key(key).map(|t| t.number), Some(3));

    // Replaying the earlier request returns its saved answer (thread #1, not created),
    // even though #1 is done and #3 now holds the key.
    let replay = sim
        .store
        .create_thread(
            &support::ctx_req("human", "weekly-1"),
            &CreateThread {
                board: BOARD.into(),
                channel: "backend".into(),
                title: "task 1".into(),
                labels: Vec::new(),
                external_key: Some(key.to_owned()),
            },
        )
        .unwrap();
    assert_eq!(replay.thread.number, n(1));
    assert!(!replay.created);
    sim.check_invariants();
}
