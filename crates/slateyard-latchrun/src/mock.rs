//! Programmable in-memory [`LatchrunClient`] for unit, daemon, and end-to-end tests.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Mutex, MutexGuard, PoisonError},
};

use crate::{
    LatchrunClient, LatchrunError, LatchrunExecOutcome, LatchrunSessionSummary, OperationStatus,
    SubmitExactRequest,
    wire::{validate_id, validate_submission},
};

/// How the mock answers one submission to an active session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockSubmit {
    /// Finish with this exit code and record it.
    Complete {
        /// Exit code to report.
        exit_code: i32,
    },
    /// Refuse. As in Latchrun, no operation record is kept.
    PolicyDenied {
        /// Reason to report.
        reason: String,
    },
    /// Act as if the service could not be reached. Nothing is recorded.
    ServiceUnavailable {
        /// Reason to report.
        reason: String,
    },
    /// Accept the command, then lose the reply.
    LostReply {
        /// What [`LatchrunClient::operation_status`] reports afterwards.
        status: OperationStatus,
    },
}

#[derive(Debug, Default)]
struct State {
    sessions: BTreeMap<String, LatchrunSessionSummary>,
    script: VecDeque<MockSubmit>,
    submissions: Vec<SubmitExactRequest>,
    /// Keyed by operation ID, which Latchrun keeps unique across sessions.
    operations: BTreeMap<String, (String, OperationStatus)>,
    unavailable: bool,
    working_dir_supported: bool,
}

impl State {
    const fn ensure_available(&self) -> Result<(), LatchrunError> {
        if self.unavailable {
            Err(LatchrunError::ServiceUnavailable("mock service is down"))
        } else {
            Ok(())
        }
    }

    fn submit(&mut self, req: &SubmitExactRequest) -> LatchrunExecOutcome {
        let operation_id = req.operation_id.clone();
        if self.unavailable {
            return LatchrunExecOutcome::ServiceUnavailable {
                reason: "mock service is down".to_owned(),
            };
        }
        if self.operations.contains_key(&operation_id) {
            return LatchrunExecOutcome::DuplicateOperation { operation_id };
        }
        if self
            .sessions
            .get(&req.session)
            .is_none_or(|session| session.state != "active")
        {
            return LatchrunExecOutcome::InactiveSession {
                session: req.session.clone(),
                reason: "session_inactive: the session is not active".to_owned(),
            };
        }
        let behavior = self
            .script
            .pop_front()
            .unwrap_or(MockSubmit::Complete { exit_code: 0 });
        let (status, outcome) = match behavior {
            MockSubmit::ServiceUnavailable { reason } => {
                return LatchrunExecOutcome::ServiceUnavailable { reason };
            }
            MockSubmit::PolicyDenied { reason } => {
                self.submissions.push(req.clone());
                return LatchrunExecOutcome::PolicyDenied {
                    operation_id,
                    reason,
                };
            }
            MockSubmit::Complete { exit_code } => (
                OperationStatus::Completed { exit_code },
                LatchrunExecOutcome::Completed {
                    operation_id: operation_id.clone(),
                    exit_code,
                },
            ),
            MockSubmit::LostReply { status } => (
                status,
                LatchrunExecOutcome::UnknownOutcome {
                    operation_id: operation_id.clone(),
                    reason: "the reply was lost; check the operation status and do not replay it"
                        .to_owned(),
                },
            ),
        };
        self.submissions.push(req.clone());
        self.operations
            .insert(operation_id, (req.session.clone(), status));
        outcome
    }
}

/// Thread-safe mock. With no scripted behavior, submissions exit with code 0.
/// Sessions are addressed by name.
#[derive(Debug, Default)]
pub struct MockLatchrunClient {
    state: Mutex<State>,
}

impl MockLatchrunClient {
    /// An available service with no sessions.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Add or replace a session.
    pub fn add_session(&self, session: LatchrunSessionSummary) {
        self.lock().sessions.insert(session.name.clone(), session);
    }

    /// Queue the behavior for the next unscripted submission.
    pub fn push_submit(&self, behavior: MockSubmit) {
        self.lock().script.push_back(behavior);
    }

    /// Take the whole service down or bring it back.
    pub fn set_available(&self, available: bool) {
        self.lock().unavailable = !available;
    }

    /// Accept `working_dir`, which the real client rejects. This models a
    /// future Latchrun that can run commands in an admitted worktree.
    pub fn set_working_dir_supported(&self, supported: bool) {
        self.lock().working_dir_supported = supported;
    }

    /// Set or change history, for example to finish an in-flight operation.
    pub fn set_operation_status(&self, session: &str, operation_id: &str, status: OperationStatus) {
        self.lock()
            .operations
            .insert(operation_id.to_owned(), (session.to_owned(), status));
    }

    /// Every submission that reached an active session, in order.
    #[must_use]
    pub fn submissions(&self) -> Vec<SubmitExactRequest> {
        self.lock().submissions.clone()
    }
}

impl LatchrunClient for MockLatchrunClient {
    fn ping(&self) -> Result<String, LatchrunError> {
        self.lock().ensure_available()?;
        Ok("mock".to_owned())
    }

    fn list_sessions(&self) -> Result<Vec<LatchrunSessionSummary>, LatchrunError> {
        let state = self.lock();
        state.ensure_available()?;
        Ok(state.sessions.values().cloned().collect())
    }

    fn inspect_session(&self, session: &str) -> Result<LatchrunSessionSummary, LatchrunError> {
        validate_id(session)?;
        let state = self.lock();
        state.ensure_available()?;
        state
            .sessions
            .get(session)
            .cloned()
            .ok_or_else(|| LatchrunError::UnknownSession(session.to_owned()))
    }

    fn submit_exact(&self, req: &SubmitExactRequest) -> Result<LatchrunExecOutcome, LatchrunError> {
        validate_submission(req)?;
        let mut state = self.lock();
        if req.working_dir.is_some() && !state.working_dir_supported {
            return Err(LatchrunError::WorkingDirUnsupported);
        }
        Ok(state.submit(req))
    }

    fn operation_status(
        &self,
        session: &str,
        operation_id: &str,
    ) -> Result<OperationStatus, LatchrunError> {
        validate_id(session)?;
        validate_id(operation_id)?;
        let state = self.lock();
        state.ensure_available()?;
        Ok(state
            .operations
            .get(operation_id)
            .filter(|(owner, _)| owner == session)
            .map_or_else(
                || OperationStatus::Unknown {
                    reason: "Latchrun has no record of the operation".to_owned(),
                },
                |(_, status)| status.clone(),
            ))
    }
}
