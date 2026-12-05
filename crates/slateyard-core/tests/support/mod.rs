//! Deterministic clock and ID source shared by the integration and simulation tests.
// Each test binary compiles this module separately and uses a different subset of it.
#![allow(dead_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use slateyard_core::{BoardStore, WriteContext};
use slateyard_model::{Clock, ClockReading, IdSource, RequestId};

/// Monotonic nanoseconds a freshly "booted" simulated machine starts at.
const BOOT_START_NS: u64 = 1_000_000_000;

/// Simulated civil time at the start of every run (2026-09-21T10:13:20Z).
const START_UTC_MS: i64 = 1_790_000_000_000;

#[derive(Debug, Clone)]
struct ClockState {
    boot: u64,
    monotonic_ns: u64,
    utc_ms: i64,
    /// Total simulated time elapsed across boots, for reporting.
    elapsed_ns: u64,
}

/// Controllable clock modelling `CLOCK_BOOTTIME` plus a boot identity.
#[derive(Debug)]
pub struct SimClock {
    state: Mutex<ClockState>,
}

fn duration_ns(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

fn duration_ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

impl SimClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ClockState {
                boot: 0,
                monotonic_ns: BOOT_START_NS,
                utc_ms: START_UTC_MS,
                elapsed_ns: 0,
            }),
        })
    }

    /// Advance both monotonic and civil time (normal running or suspend: `CLOCK_BOOTTIME`
    /// keeps counting while the machine sleeps).
    pub fn advance(&self, duration: Duration) {
        self.advance_ns(duration_ns(duration));
    }

    pub fn advance_ns(&self, ns: u64) {
        let mut state = self.state.lock().unwrap();
        state.monotonic_ns = state.monotonic_ns.saturating_add(ns);
        state.utc_ms = state
            .utc_ms
            .saturating_add(i64::try_from(ns / 1_000_000).unwrap());
        state.elapsed_ns = state.elapsed_ns.saturating_add(ns);
    }

    /// Jump only the civil wall clock (NTP correction, manual change). Leases must not care.
    pub fn jump_wall_clock(&self, delta_ms: i64) {
        let mut state = self.state.lock().unwrap();
        state.utc_ms = state.utc_ms.saturating_add(delta_ms);
    }

    /// Reboot: new boot identity, monotonic clock restarts, civil time moves on.
    pub fn reboot(&self, downtime: Duration) {
        let mut state = self.state.lock().unwrap();
        state.boot = state.boot.saturating_add(1);
        state.monotonic_ns = BOOT_START_NS;
        state.utc_ms = state.utc_ms.saturating_add(duration_ms(downtime));
        state.elapsed_ns = state.elapsed_ns.saturating_add(duration_ns(downtime));
    }

    pub fn monotonic_ns(&self) -> u64 {
        self.state.lock().unwrap().monotonic_ns
    }

    pub fn clock_id(&self) -> String {
        format!("sim-boot-{}", self.state.lock().unwrap().boot)
    }

    pub fn elapsed(&self) -> Duration {
        Duration::from_nanos(self.state.lock().unwrap().elapsed_ns)
    }
}

impl Clock for SimClock {
    fn now(&self) -> ClockReading {
        let state = self.state.lock().unwrap();
        ClockReading {
            clock_id: format!("sim-boot-{}", state.boot),
            monotonic_ns: state.monotonic_ns,
            utc_ms: state.utc_ms,
        }
    }
}

/// Sequential, reproducible identifiers.
#[derive(Debug, Default)]
pub struct SimIds {
    next: AtomicU64,
}

impl SimIds {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn bump(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }
}

impl IdSource for SimIds {
    fn next_ulid(&self) -> String {
        format!("01SIM{:021}", self.bump())
    }

    fn next_token(&self) -> String {
        format!("tok{:029}", self.bump())
    }
}

pub fn ctx(actor: &str) -> WriteContext {
    WriteContext::new(actor).unwrap()
}

pub fn ctx_req(actor: &str, request_id: &str) -> WriteContext {
    WriteContext::new(actor)
        .unwrap()
        .with_request_id(RequestId::new(request_id).unwrap())
}

pub fn memory_store(clock: &Arc<SimClock>, ids: &Arc<SimIds>) -> BoardStore {
    BoardStore::open_in_memory(clock.clone(), ids.clone()).unwrap()
}
