//! Thin async I/O shell for [`RecoverySupervisor`].
//!
//! Delegates all synchronous lifecycle and generation state mutations to
//! [`core::SupervisorCore`] and [`core::SessionGeneration`], executing the
//! returned `#[must_use]` [`core::SupervisorEffect`] commands strictly outside
//! `core.write()`.

#![allow(unfulfilled_lint_expectations)]

mod core;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::error::{RealtimeError, Result};
use crate::recovery::{
    DeliveryCertainty, RecoveredSession, RecoveryCause, RecoveryContext, RecoveryContinuity,
    RecoveryDisposition, RecoveryPolicy,
};
use crate::session::RealtimeSession;

pub use core::error_category;
#[cfg(any(test, feature = "gemini-interactions"))]
pub(crate) use core::parse_duration_string;
#[cfg(test)]
pub(crate) use core::{
    AttemptBudget, AttemptContext, AttemptKind, AttemptTransition, ConfigSnapshot, GenerationEvent,
    GenerationPhase, ManagedState, ReplacementPhase, ReplacementTxn, SupervisorCore,
    SupervisorEffect,
};
#[cfg(not(test))]
pub(crate) use core::{
    AttemptContext, AttemptKind, AttemptTransition, ConfigSnapshot, ManagedState, ReplacementTxn,
    SupervisorCore, SupervisorEffect,
};
pub(crate) use core::{FailureReport, RecoveryOutcome, SessionGeneration, TransportStatus};

use core::{
    AttemptStep, CandidateGuardDirective, PlannedStep, ReactiveStep, ResumptionStep,
    fatal_cause_terminal_error, terminal_error_projection,
};

/// Detach a rejected candidate on single-client stateful transports before
/// falling back to `close()` so each step has its own bounded timeout and a
/// timeout during `suspend_detached()` still releases the local socket.
pub(super) async fn retire_rejected_candidate(candidate: Arc<dyn RealtimeSession>) {
    let detached = matches!(
        tokio::time::timeout(Duration::from_secs(2), candidate.suspend_detached()).await,
        Ok(Ok(true))
    );
    if !detached {
        let _ = tokio::time::timeout(Duration::from_secs(2), candidate.close()).await;
    }
}

/// RAII cleanup guard for unpublished candidate sessions.
struct CandidateCleanupGuard {
    session: Option<Arc<dyn RealtimeSession>>,
    detach_first: bool,
}

impl CandidateCleanupGuard {
    fn new(session: Arc<dyn RealtimeSession>) -> Self {
        Self { session: Some(session), detach_first: false }
    }

    fn mark_detach_first(&mut self) {
        self.detach_first = true;
    }

    fn disarm(&mut self) {
        self.session.take();
    }
}

impl Drop for CandidateCleanupGuard {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            let detach_first = self.detach_first;
            tokio::spawn(async move {
                if detach_first {
                    retire_rejected_candidate(session).await;
                } else {
                    let _ = tokio::time::timeout(Duration::from_secs(2), session.close()).await;
                }
            });
        }
    }
}

/// Wraps an admission or provider write error into [`RealtimeError::WriteFailed`]
/// **except** for fatal [`RealtimeError::InteractionExpired`], which is preserved
/// directly so callers never lose `"interaction_expired"` classification.
fn wrap_non_expired_write_error(err: RealtimeError, certainty: DeliveryCertainty) -> RealtimeError {
    if matches!(err, RealtimeError::InteractionExpired) {
        RealtimeError::InteractionExpired
    } else {
        RealtimeError::write_failed(Arc::new(err), certainty)
    }
}

/// The algebraic recovery supervisor.
pub(crate) struct RecoverySupervisor {
    policy: RecoveryPolicy,
    core: Arc<tokio::sync::RwLock<SupervisorCore>>,
    reconnected_epoch: Arc<AtomicU64>,
    replacement_lock: Arc<tokio::sync::Mutex<()>>,
    generation_tx: tokio::sync::watch::Sender<u64>,
    liveness_tx: tokio::sync::watch::Sender<crate::recovery::TransportLiveness>,
    #[cfg(any(test, feature = "recovery-test-utils"))]
    test_recovery_barrier:
        Arc<parking_lot::Mutex<Option<Arc<crate::recovery::TestRecoveryBarrier>>>>,
}

impl RecoverySupervisor {
    /// Create a new recovery supervisor.
    pub(crate) fn new(
        policy: RecoveryPolicy,
        initial_config: crate::config::RealtimeConfig,
    ) -> Self {
        let (generation_tx, _) = tokio::sync::watch::channel(0);
        let reconnected_epoch = Arc::new(AtomicU64::new(0));
        let core = SupervisorCore {
            state: ManagedState::Uninitialized,
            config: ConfigSnapshot { config: initial_config, revision: 0 },
            next_generation_id: 0,
            next_txn_id: 1,
            reconnected_epoch: Arc::clone(&reconnected_epoch),
        };
        let (liveness_tx, _) = tokio::sync::watch::channel(core.liveness());
        Self {
            policy,
            core: Arc::new(tokio::sync::RwLock::new(core)),
            reconnected_epoch,
            replacement_lock: Arc::new(tokio::sync::Mutex::new(())),
            generation_tx,
            liveness_tx,
            #[cfg(any(test, feature = "recovery-test-utils"))]
            test_recovery_barrier: Arc::new(parking_lot::Mutex::new(None)),
        }
    }

    /// Helper constructor for tests or initial session setup.
    #[cfg(test)]
    pub(crate) fn with_initial_session(
        policy: RecoveryPolicy,
        config: Arc<tokio::sync::RwLock<crate::config::RealtimeConfig>>,
        initial_session: Arc<dyn RealtimeSession>,
    ) -> Self {
        let initial_cfg = match config.try_read() {
            Ok(guard) => guard.clone(),
            Err(_) => crate::config::RealtimeConfig::default(),
        };
        let (generation_tx, _) = tokio::sync::watch::channel(0);
        let reconnected_epoch = Arc::new(AtomicU64::new(0));
        let gen_0 = Arc::new(SessionGeneration::new(0, initial_session));
        let core = SupervisorCore {
            state: ManagedState::Serving { active: gen_0, planned: None },
            config: ConfigSnapshot { config: initial_cfg, revision: 0 },
            next_generation_id: 1,
            next_txn_id: 1,
            reconnected_epoch: Arc::clone(&reconnected_epoch),
        };
        let (liveness_tx, _) = tokio::sync::watch::channel(core.liveness());
        Self {
            policy,
            core: Arc::new(tokio::sync::RwLock::new(core)),
            reconnected_epoch,
            replacement_lock: Arc::new(tokio::sync::Mutex::new(())),
            generation_tx,
            liveness_tx,
            #[cfg(any(test, feature = "recovery-test-utils"))]
            test_recovery_barrier: Arc::new(parking_lot::Mutex::new(None)),
        }
    }

    /// Set an integration test recovery barrier to hold managed recovery in `TransportStatus::Recovering`.
    #[cfg(any(test, feature = "recovery-test-utils"))]
    pub(crate) fn set_recovery_barrier_for_testing(
        &self,
        barrier: Arc<crate::recovery::TestRecoveryBarrier>,
    ) {
        *self.test_recovery_barrier.lock() = Some(barrier);
    }

    /// Exhaustively interprets pure [`SupervisorEffect`] commands outside `core.write()`.
    async fn execute_effects(&self, effects: Vec<SupervisorEffect>) {
        for effect in effects {
            match effect {
                SupervisorEffect::CancelPlanned(token) => token.cancel(),
                SupervisorEffect::BroadcastGeneration(gen_id) => {
                    let _ = self.generation_tx.send(gen_id);
                }
                SupervisorEffect::PublishTxnOutcome { outcome_tx, outcome } => {
                    let _ = outcome_tx.send(Some(outcome));
                }
                SupervisorEffect::CloseSessionBackground(old) => {
                    tokio::spawn(async move {
                        let _ = tokio::time::timeout(Duration::from_secs(2), old.close()).await;
                    });
                }
                SupervisorEffect::CloseSessionBlocking(session) => {
                    let _ = tokio::time::timeout(Duration::from_secs(2), session.close()).await;
                }
                SupervisorEffect::RetireCandidate(candidate) => {
                    retire_rejected_candidate(candidate).await;
                }
                SupervisorEffect::SpawnReplacementWorker { originating_gen, txn } => {
                    self.spawn_replacement_worker(originating_gen, txn);
                }
            }
        }
    }

    /// Static effect interpreter used inside spawned replacement workers.
    async fn execute_worker_effects(
        core_lock: &Arc<tokio::sync::RwLock<SupervisorCore>>,
        generation_tx: &tokio::sync::watch::Sender<u64>,
        liveness_tx: &tokio::sync::watch::Sender<crate::recovery::TransportLiveness>,
        effects: Vec<SupervisorEffect>,
        mut candidate_guard: Option<CandidateCleanupGuard>,
    ) {
        for effect in effects {
            match effect {
                SupervisorEffect::CancelPlanned(token) => token.cancel(),
                SupervisorEffect::BroadcastGeneration(gen_id) => {
                    let _ = generation_tx.send(gen_id);
                }
                SupervisorEffect::PublishTxnOutcome { outcome_tx, outcome } => {
                    let _ = outcome_tx.send(Some(outcome));
                }
                SupervisorEffect::CloseSessionBackground(old) => {
                    tokio::spawn(async move {
                        let _ = tokio::time::timeout(Duration::from_secs(2), old.close()).await;
                    });
                }
                SupervisorEffect::CloseSessionBlocking(session) => {
                    let _ = tokio::time::timeout(Duration::from_secs(2), session.close()).await;
                }
                SupervisorEffect::RetireCandidate(candidate) => {
                    // Keep `candidate_guard` armed (`detach_first = true`) during retirement
                    // so cancellation still runs bounded detach-then-close.
                    retire_rejected_candidate(candidate).await;
                    if let Some(ref mut cg) = candidate_guard {
                        cg.disarm();
                    }
                }
                SupervisorEffect::SpawnReplacementWorker { .. } => {
                    unreachable!("worker step never spawns a nested replacement worker")
                }
            }
        }
        let core = core_lock.read().await;
        Self::sync_liveness(&core, liveness_tx);
    }

    /// Install the initial session (generation 0).
    pub(crate) async fn set_initial_session(
        &self,
        session: Arc<dyn RealtimeSession>,
    ) -> Result<SessionGeneration> {
        let (gen_item, effects) = {
            let mut core = self.core.write().await;
            let out = core.set_initial_session(session)?;
            Self::sync_liveness(&core, &self.liveness_tx);
            out
        };
        self.execute_effects(effects).await;
        Ok(gen_item)
    }

    /// Retrieve a watcher for generation change signals.
    pub(crate) fn subscribe_generation(&self) -> tokio::sync::watch::Receiver<u64> {
        self.generation_tx.subscribe()
    }

    pub(crate) fn subscribe_liveness(
        &self,
    ) -> tokio::sync::watch::Receiver<crate::recovery::TransportLiveness> {
        self.liveness_tx.subscribe()
    }

    fn sync_liveness(
        core: &SupervisorCore,
        liveness_tx: &tokio::sync::watch::Sender<crate::recovery::TransportLiveness>,
    ) {
        let next = core.liveness();
        liveness_tx.send_if_modified(|current| {
            if *current != next {
                *current = next;
                true
            } else {
                false
            }
        });
    }

    /// Continuity classification of the currently active session generation, if any.
    pub(crate) async fn active_generation_continuity(&self) -> Option<RecoveryContinuity> {
        self.get_active_generation().await.ok().and_then(|g| g.continuity)
    }

    /// Monotonic count of non-resumed reconnections published so far.
    pub(crate) fn active_reconnected_epoch(&self) -> u64 {
        self.reconnected_epoch.load(Ordering::Acquire)
    }

    /// Check current transport status projection.
    pub(crate) async fn status(&self) -> TransportStatus {
        self.core.read().await.status()
    }

    /// Check if currently connected and healthy for writes.
    pub(crate) async fn is_connected(&self) -> bool {
        let core = self.core.read().await;
        match &core.state {
            ManagedState::Serving { active, .. } => {
                active.is_writable() && active.session.is_connected()
            }
            _ => false,
        }
    }

    /// Advisory check: true iff the supervisor is `Serving`, the active
    /// generation is writable and connected, and the underlying session
    /// reports turn quiescence.
    pub(crate) async fn is_quiescent(&self) -> bool {
        let session = {
            let core = self.core.read().await;
            match &core.state {
                ManagedState::Serving { active, .. }
                    if active.is_writable() && active.session.is_connected() =>
                {
                    Arc::clone(&active.session)
                }
                _ => return false,
            }
        };
        session.is_quiescent()
    }

    /// Retrieve the currently authoritative session generation for reading events.
    pub(crate) async fn get_active_generation(&self) -> Result<SessionGeneration> {
        self.core.read().await.get_active_generation()
    }

    /// Admit a write operation before invoking the raw session.
    pub(crate) async fn admit_write(&self) -> Result<SessionGeneration> {
        self.core.read().await.admit_write()
    }

    /// Mutate the canonical configuration atomically and return the new snapshot.
    pub(crate) async fn update_config<F>(&self, mutate: F) -> ConfigSnapshot
    where
        F: FnOnce(&mut crate::config::RealtimeConfig),
    {
        let mut core = self.core.write().await;
        mutate(&mut core.config.config);
        core.config.revision = core.config.revision.wrapping_add(1);
        core.config.clone()
    }

    /// Get coherent configuration and revision snapshot.
    pub(crate) async fn get_config(&self) -> ConfigSnapshot {
        self.core.read().await.config.clone()
    }

    /// Atomically publish a newly created replacement session.
    pub(crate) async fn publish_replacement(
        &self,
        new_session: Arc<dyn RealtimeSession>,
        expected_revision: u64,
    ) -> Result<SessionGeneration> {
        let _flight_permit = self.replacement_lock.lock().await;
        let mut candidate_guard = CandidateCleanupGuard::new(new_session.clone());
        let (gen_item, effects) =
            self.core.write().await.publish_replacement(new_session, expected_revision)?;
        candidate_guard.disarm();
        self.execute_effects(effects).await;
        Ok(gen_item)
    }

    /// Execute an intentional context resumption under the supervisor using a connection factory.
    pub(crate) async fn execute_resumption_with<F, Fut>(
        &self,
        queued_snapshot: ConfigSnapshot,
        connect_fn: F,
    ) -> Result<SessionGeneration>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Arc<dyn RealtimeSession>>>,
    {
        #[cfg(any(test, feature = "recovery-test-utils"))]
        {
            if let Some(barrier) = self.test_recovery_barrier.lock().as_ref() {
                barrier.on_resumption_flight_entering();
            }
        }

        let _flight_permit = self.replacement_lock.lock().await;

        let current_active_id = {
            let core = self.core.read().await;
            if core.config.revision != queued_snapshot.revision {
                return Err(RealtimeError::config(
                    "stale config revision prior to resumption connect",
                ));
            }
            match &core.state {
                ManagedState::Terminal { reason, .. } => {
                    return Err(terminal_error_projection(reason));
                }
                ManagedState::Uninitialized | ManagedState::Recovering { .. } => {
                    return Err(RealtimeError::NotConnected);
                }
                ManagedState::Serving { active, .. } => active.id,
            }
        };

        tracing::info!(
            "Executing intentional context resumption under supervisor single-flight boundary."
        );
        let new_session_arc = connect_fn().await?;
        let mut candidate_guard = CandidateCleanupGuard::new(new_session_arc.clone());

        let (generation, effects) = loop {
            let step = {
                let mut core = self.core.write().await;
                let out = core.try_commit_resumption(
                    current_active_id,
                    &queued_snapshot,
                    &new_session_arc,
                );
                Self::sync_liveness(&core, &self.liveness_tx);
                out
            };
            match step {
                ResumptionStep::WaitGracefulEnd(pending_active) => {
                    pending_active.wait_graceful_end_pending().await;
                }
                ResumptionStep::Committed { generation, effects } => break (generation, effects),
                ResumptionStep::Rejected(err) => return Err(err),
            }
        };

        candidate_guard.disarm();
        self.execute_effects(effects).await;
        Ok(generation)
    }

    /// Execute a proactive planned replacement (make-before-break or break-before-make).
    pub(crate) async fn execute_planned_replacement(
        &self,
        report_generation: u64,
        cause: RecoveryCause,
    ) -> Result<RecoveryOutcome> {
        let (txn, mut outcome_rx, effects) = loop {
            let step = {
                let mut core = self.core.write().await;
                let out = core.begin_planned_replacement(
                    report_generation,
                    cause.clone(),
                    tokio::time::Instant::now(),
                    self.policy.deadline(),
                );
                Self::sync_liveness(&core, &self.liveness_tx);
                out
            };
            match step {
                PlannedStep::WaitGracefulEnd(wait_gen) => {
                    wait_gen.wait_graceful_end_pending().await;
                }
                PlannedStep::Immediate(res) => return res,
                PlannedStep::AwaitTxn { txn, outcome_rx, effects } => {
                    break (txn, outcome_rx, effects);
                }
            }
        };

        self.execute_effects(effects).await;
        Self::await_txn_outcome(&mut outcome_rx, &txn).await
    }

    /// Report a failure in the active session.
    pub(crate) async fn report_failure(&self, report: FailureReport) -> Result<RecoveryOutcome> {
        let step = {
            let mut core = self.core.write().await;
            let out = core.begin_reactive_recovery(
                report,
                tokio::time::Instant::now(),
                self.policy.deadline(),
            );
            Self::sync_liveness(&core, &self.liveness_tx);
            out
        };
        let (txn, mut outcome_rx, effects) = match step {
            ReactiveStep::Immediate(res) => return res,
            ReactiveStep::AwaitTxn { txn, outcome_rx, effects } => (txn, outcome_rx, effects),
        };

        self.execute_effects(effects).await;
        Self::await_txn_outcome(&mut outcome_rx, &txn).await
    }

    async fn await_txn_outcome(
        outcome_rx: &mut tokio::sync::watch::Receiver<Option<Result<RecoveryOutcome>>>,
        txn: &Arc<ReplacementTxn>,
    ) -> Result<RecoveryOutcome> {
        loop {
            if let Some(ref outcome) = *outcome_rx.borrow_and_update() {
                return outcome.clone();
            }

            let current_deadline = txn.snapshot_phase().deadline();
            let timeout_res = tokio::time::timeout_at(current_deadline, outcome_rx.changed()).await;
            match timeout_res {
                Ok(Ok(())) => {
                    if let Some(ref outcome) = *outcome_rx.borrow_and_update() {
                        return outcome.clone();
                    }
                }
                Ok(Err(_)) => {
                    return Err(RealtimeError::provider(
                        "recovery transaction dropped without outcome",
                    ));
                }
                Err(_) => {
                    return Err(RealtimeError::Timeout(
                        "deadline expired waiting for recovery transaction outcome".to_string(),
                    ));
                }
            }
        }
    }

    /// Single unified worker owning both planned preparation and reactive recovery attempts.
    fn spawn_replacement_worker(
        &self,
        originating_gen: Arc<SessionGeneration>,
        txn: Arc<ReplacementTxn>,
    ) {
        let core_lock = Arc::clone(&self.core);
        let replacement_lock = Arc::clone(&self.replacement_lock);
        let generation_tx = self.generation_tx.clone();
        let liveness_tx = self.liveness_tx.clone();
        let policy = self.policy.clone();
        #[cfg(any(test, feature = "recovery-test-utils"))]
        let test_recovery_barrier = Arc::clone(&self.test_recovery_barrier);

        tokio::spawn(async move {
            let initial_phase = txn.snapshot_phase();
            let initial_kind = if initial_phase.is_recovering() {
                AttemptKind::Recovering
            } else {
                AttemptKind::Planned
            };

            let recovery_impl = match originating_gen.session.recovery() {
                Some(r) => r,
                None => {
                    let err = RealtimeError::provider("active session does not support recovery");
                    tracing::error!(
                        generation = originating_gen.id,
                        error_category = error_category(&err),
                        "recovery not supported"
                    );
                    let ctx = AttemptContext {
                        originating_gen_id: originating_gen.id,
                        kind: initial_kind,
                        attempt_idx: 1,
                        max_attempts: 1,
                        expected_revision: None,
                        recovery_impl: None,
                    };
                    let _ = Self::apply_attempt_result(
                        &core_lock,
                        &generation_tx,
                        &liveness_tx,
                        &txn,
                        ctx,
                        Err(err),
                    )
                    .await;
                    return;
                }
            };

            if recovery_impl.classify(initial_phase.cause()) == RecoveryDisposition::Fatal {
                let err = fatal_cause_terminal_error(
                    initial_phase.cause(),
                    "fatal recovery cause detected; performing zero provider attempts",
                );
                tracing::warn!(
                    generation = originating_gen.id,
                    error_category = error_category(&err),
                    "fatal cause classification"
                );
                let ctx = AttemptContext {
                    originating_gen_id: originating_gen.id,
                    kind: initial_kind,
                    attempt_idx: 1,
                    max_attempts: 1,
                    expected_revision: None,
                    recovery_impl: Some(recovery_impl),
                };
                let _ = Self::apply_attempt_result(
                    &core_lock,
                    &generation_tx,
                    &liveness_tx,
                    &txn,
                    ctx,
                    Err(err),
                )
                .await;
                return;
            }

            let max_attempts = policy.max_attempts().get();
            let mut budget = core::AttemptBudget::new(initial_kind, max_attempts);

            loop {
                let phase = txn.snapshot_phase();

                if phase.is_recovering() && budget.kind() == AttemptKind::Planned {
                    budget.promote_to_recovering(max_attempts);
                    tracing::info!(
                        generation = originating_gen.id,
                        max_attempts,
                        "promoted to reactive recovery; resetting attempt budget"
                    );
                }

                let Some(attempt_nz) = budget.next_attempt() else {
                    break;
                };
                let attempt_idx = attempt_nz.get();
                let attempt_kind = budget.kind();
                let current_max = budget.max_attempts();

                if txn.cancel_token.is_cancelled() {
                    tracing::info!(
                        generation = originating_gen.id,
                        "replacement transaction cancelled"
                    );
                    let ctx = AttemptContext {
                        originating_gen_id: originating_gen.id,
                        kind: attempt_kind,
                        attempt_idx,
                        max_attempts: current_max,
                        expected_revision: None,
                        recovery_impl: Some(recovery_impl),
                    };
                    let _ = Self::apply_attempt_result(
                        &core_lock,
                        &generation_tx,
                        &liveness_tx,
                        &txn,
                        ctx,
                        Err(RealtimeError::SessionClosed),
                    )
                    .await;
                    return;
                }

                if phase.is_recovering()
                    && recovery_impl.classify(phase.cause()) == RecoveryDisposition::Fatal
                {
                    let err = fatal_cause_terminal_error(
                        phase.cause(),
                        "fatal failure cause classified during recovery; aborting attempts",
                    );
                    tracing::warn!(
                        generation = originating_gen.id,
                        attempt = attempt_idx,
                        error_category = error_category(&err),
                        "fatal cause classification during recovery"
                    );
                    let ctx = AttemptContext {
                        originating_gen_id: originating_gen.id,
                        kind: attempt_kind,
                        attempt_idx,
                        max_attempts: current_max,
                        expected_revision: None,
                        recovery_impl: Some(recovery_impl),
                    };
                    let _ = Self::apply_attempt_result(
                        &core_lock,
                        &generation_tx,
                        &liveness_tx,
                        &txn,
                        ctx,
                        Err(err),
                    )
                    .await;
                    return;
                }

                #[cfg(any(test, feature = "recovery-test-utils"))]
                {
                    if let Some(barrier) = test_recovery_barrier.lock().as_ref() {
                        barrier.on_recovery_flight_entering();
                    }
                }

                let _flight_permit = replacement_lock.lock().await;

                #[cfg(any(test, feature = "recovery-test-utils"))]
                {
                    let maybe_barrier = test_recovery_barrier.lock().clone();
                    if let Some(barrier) = maybe_barrier {
                        if phase.is_recovering() {
                            barrier.on_recovering().await;
                        } else {
                            barrier.on_planned().await;
                        }
                    }
                }

                let now = tokio::time::Instant::now();
                let current_deadline = phase.deadline();
                if now >= current_deadline {
                    let phase_now = txn.snapshot_phase();
                    if phase_now.is_recovering() && now < phase_now.deadline() {
                        tracing::info!(
                            generation = originating_gen.id,
                            attempt = attempt_idx,
                            "planned deadline expired but promoted to recovery; continuing under fresh deadline"
                        );
                        if budget.kind() == AttemptKind::Planned {
                            budget.promote_to_recovering(max_attempts);
                        }
                        continue;
                    }

                    let msg = "replacement deadline expired before attempt".to_string();
                    tracing::warn!(
                        generation = originating_gen.id,
                        attempt = attempt_idx,
                        "replacement deadline expired before attempt"
                    );
                    let ctx = AttemptContext {
                        originating_gen_id: originating_gen.id,
                        kind: attempt_kind,
                        attempt_idx,
                        max_attempts: current_max,
                        expected_revision: None,
                        recovery_impl: Some(recovery_impl),
                    };
                    let _ = Self::apply_attempt_result(
                        &core_lock,
                        &generation_tx,
                        &liveness_tx,
                        &txn,
                        ctx,
                        Err(RealtimeError::Timeout(msg)),
                    )
                    .await;
                    return;
                }

                let snapshot = core_lock.read().await.config.clone();
                let context = RecoveryContext::new(
                    attempt_nz,
                    phase.cause(),
                    &snapshot.config,
                    phase.context_deadline(),
                );

                tracing::debug!(
                    generation = originating_gen.id,
                    attempt = attempt_idx,
                    "building replacement candidate"
                );

                let attempt_res = tokio::select! {
                    _ = txn.cancel_token.cancelled() => {
                        tracing::debug!(
                            generation = originating_gen.id,
                            attempt = attempt_idx,
                            "replacement candidate cancelled during connection"
                        );
                        let ctx = AttemptContext {
                            originating_gen_id: originating_gen.id,
                            kind: attempt_kind,
                            attempt_idx,
                            max_attempts: current_max,
                            expected_revision: None,
                            recovery_impl: Some(recovery_impl),
                        };
                        let _ = Self::apply_attempt_result(
                            &core_lock,
                            &generation_tx,
                            &liveness_tx,
                            &txn,
                            ctx,
                            Err(RealtimeError::SessionClosed),
                        ).await;
                        return;
                    }
                    _ = tokio::time::sleep_until(current_deadline) => {
                        let now_timeout = tokio::time::Instant::now();
                        let phase_timeout = txn.snapshot_phase();
                        if phase_timeout.is_recovering() && now_timeout < phase_timeout.deadline() {
                            tracing::info!(
                                generation = originating_gen.id,
                                attempt = attempt_idx,
                                "in-flight attempt timed out under planned deadline after promotion; continuing under fresh deadline"
                            );
                            if budget.kind() == AttemptKind::Planned {
                                budget.promote_to_recovering(max_attempts);
                            }
                            continue;
                        }
                        let msg = "replacement deadline expired during connection attempt".to_string();
                        tracing::warn!(
                            generation = originating_gen.id,
                            attempt = attempt_idx,
                            "replacement deadline expired during connection attempt"
                        );
                        let ctx = AttemptContext {
                            originating_gen_id: originating_gen.id,
                            kind: attempt_kind,
                            attempt_idx,
                            max_attempts: current_max,
                            expected_revision: None,
                            recovery_impl: Some(recovery_impl),
                        };
                        let _ = Self::apply_attempt_result(
                            &core_lock,
                            &generation_tx,
                            &liveness_tx,
                            &txn,
                            ctx,
                            Err(RealtimeError::Timeout(msg)),
                        ).await;
                        return;
                    }
                    res = recovery_impl.recover(context) => res,
                };

                let ctx = AttemptContext {
                    originating_gen_id: originating_gen.id,
                    kind: attempt_kind,
                    attempt_idx,
                    max_attempts: current_max,
                    expected_revision: Some(snapshot.revision),
                    recovery_impl: Some(recovery_impl),
                };
                let transition = Self::apply_attempt_result(
                    &core_lock,
                    &generation_tx,
                    &liveness_tx,
                    &txn,
                    ctx,
                    attempt_res,
                )
                .await;

                match transition {
                    AttemptTransition::Published
                    | AttemptTransition::KeepServing
                    | AttemptTransition::Terminal => {
                        return;
                    }
                    AttemptTransition::RetryRecovering => {
                        if attempt_kind == AttemptKind::Planned {
                            tracing::info!(
                                generation = originating_gen.id,
                                "planned-origin attempt completed after promotion to recovery; resetting to fresh reactive budget"
                            );
                            budget.promote_to_recovering(max_attempts);
                            continue;
                        }

                        if !budget.is_at_limit() {
                            let current_deadline = txn.snapshot_phase().deadline();
                            let now_after = tokio::time::Instant::now();
                            if now_after >= current_deadline {
                                let msg = "recovery deadline expired during backoff calculation"
                                    .to_string();
                                let ctx = AttemptContext {
                                    originating_gen_id: originating_gen.id,
                                    kind: attempt_kind,
                                    attempt_idx,
                                    max_attempts: current_max,
                                    expected_revision: None,
                                    recovery_impl: Some(recovery_impl),
                                };
                                let _ = Self::apply_attempt_result(
                                    &core_lock,
                                    &generation_tx,
                                    &liveness_tx,
                                    &txn,
                                    ctx,
                                    Err(RealtimeError::Timeout(msg)),
                                )
                                .await;
                                return;
                            }

                            let backoff = budget.compute_backoff(&policy, current_deadline);
                            if !backoff.is_zero() {
                                tokio::select! {
                                    _ = txn.cancel_token.cancelled() => {
                                        let ctx = AttemptContext {
                                            originating_gen_id: originating_gen.id,
                                            kind: attempt_kind,
                                            attempt_idx,
                                            max_attempts: current_max,
                                            expected_revision: None,
                                            recovery_impl: Some(recovery_impl),
                                        };
                                        let _ = Self::apply_attempt_result(
                                            &core_lock,
                                            &generation_tx,
                                            &liveness_tx,
                                            &txn,
                                            ctx,
                                            Err(RealtimeError::SessionClosed),
                                        ).await;
                                        return;
                                    }
                                    _ = tokio::time::sleep_until(current_deadline) => {
                                        let msg = "recovery deadline expired during backoff sleep".to_string();
                                        let ctx = AttemptContext {
                                            originating_gen_id: originating_gen.id,
                                            kind: attempt_kind,
                                            attempt_idx,
                                            max_attempts: current_max,
                                            expected_revision: None,
                                            recovery_impl: Some(recovery_impl),
                                        };
                                        let _ = Self::apply_attempt_result(
                                            &core_lock,
                                            &generation_tx,
                                            &liveness_tx,
                                            &txn,
                                            ctx,
                                            Err(RealtimeError::Timeout(msg)),
                                        ).await;
                                        return;
                                    }
                                    _ = tokio::time::sleep(backoff) => {}
                                }
                            }
                        }
                    }
                }
            }

            let effects = {
                let mut core = core_lock.write().await;
                let effects = core.defensive_terminalize_worker(originating_gen.id, &txn);
                Self::sync_liveness(&core, &liveness_tx);
                effects
            };
            Self::execute_worker_effects(&core_lock, &generation_tx, &liveness_tx, effects, None)
                .await;
        });
    }

    /// Centralized candidate publication/finalization helper executing
    /// [`SupervisorCore::step_attempt_result`] and running returned effects outside locks.
    pub(super) async fn apply_attempt_result(
        core_lock: &Arc<tokio::sync::RwLock<SupervisorCore>>,
        generation_tx: &tokio::sync::watch::Sender<u64>,
        liveness_tx: &tokio::sync::watch::Sender<crate::recovery::TransportLiveness>,
        txn: &Arc<ReplacementTxn>,
        ctx: AttemptContext<'_>,
        result: Result<RecoveredSession>,
    ) -> AttemptTransition {
        let mut candidate_guard = match &result {
            Ok(recovered) => Some(CandidateCleanupGuard::new(recovered.session.clone())),
            Err(_) => None,
        };

        let (transition, guard_directive, effects) = loop {
            let step = {
                let mut core = core_lock.write().await;
                let step = core.step_attempt_result(txn, &ctx, &result);
                Self::sync_liveness(&core, liveness_tx);
                step
            };
            match step {
                AttemptStep::WaitGracefulEnd(pending_active) => {
                    pending_active.wait_graceful_end_pending().await;
                }
                AttemptStep::Decided { transition, guard_directive, effects } => {
                    break (transition, guard_directive, effects);
                }
            }
        };

        match guard_directive {
            CandidateGuardDirective::None => {}
            CandidateGuardDirective::Disarm => {
                if let Some(ref mut cg) = candidate_guard {
                    cg.disarm();
                }
            }
            CandidateGuardDirective::MarkDetachFirst => {
                if let Some(ref mut cg) = candidate_guard {
                    cg.mark_detach_first();
                }
            }
        }

        Self::execute_worker_effects(
            core_lock,
            generation_tx,
            liveness_tx,
            effects,
            candidate_guard,
        )
        .await;
        transition
    }

    /// Close the session gracefully and mark supervisor as closed.
    pub(crate) async fn close(&self) -> Result<()> {
        let effects = {
            let mut core = self.core.write().await;
            let effects = core.close_all();
            Self::sync_liveness(&core, &self.liveness_tx);
            effects
        };
        self.execute_effects(effects).await;
        Ok(())
    }

    /// Complete the active stateful session silently while leaving buffered
    /// final usage events drainable via `next_event()`.
    pub(crate) async fn complete_silently(&self) -> Result<bool> {
        self.execute_graceful_end(|session| async move { session.complete_silently().await }).await
    }

    /// Detach the active transport without terminating server-side state,
    /// leaving buffered events drainable via `next_event()`.
    pub(crate) async fn suspend_detached(&self) -> Result<bool> {
        self.execute_graceful_end(|session| async move { session.suspend_detached().await }).await
    }

    async fn execute_graceful_end<F, Fut>(&self, op: F) -> Result<bool>
    where
        F: FnOnce(Arc<dyn RealtimeSession>) -> Fut,
        Fut: std::future::Future<Output = Result<bool>>,
    {
        struct PendingGracefulEndGuard {
            generation: Option<Arc<SessionGeneration>>,
            core: Arc<tokio::sync::RwLock<SupervisorCore>>,
            liveness_tx: tokio::sync::watch::Sender<crate::recovery::TransportLiveness>,
        }
        impl Drop for PendingGracefulEndGuard {
            fn drop(&mut self) {
                if let Some(generation) = self.generation.take() {
                    if let Ok(core_guard) = self.core.try_write() {
                        generation.clear_graceful_end_pending();
                        RecoverySupervisor::sync_liveness(&core_guard, &self.liveness_tx);
                    } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        let core = Arc::clone(&self.core);
                        let liveness_tx = self.liveness_tx.clone();
                        handle.spawn(async move {
                            let core_guard = core.write().await;
                            generation.clear_graceful_end_pending();
                            RecoverySupervisor::sync_liveness(&core_guard, &liveness_tx);
                        });
                    } else {
                        generation.clear_graceful_end_pending();
                    }
                }
            }
        }

        let active_arc = {
            let mut core = self.core.write().await;
            match &mut core.state {
                ManagedState::Uninitialized | ManagedState::Recovering { .. } => {
                    return Err(RealtimeError::write_failed(
                        Arc::new(RealtimeError::NotConnected),
                        DeliveryCertainty::NotAttempted,
                    ));
                }
                ManagedState::Terminal { reason, .. } => {
                    let cause = terminal_error_projection(reason);
                    return Err(wrap_non_expired_write_error(
                        cause,
                        DeliveryCertainty::NotAttempted,
                    ));
                }
                ManagedState::Serving { active, .. } => {
                    if !active.is_writable() || !active.begin_graceful_end_pending() {
                        return Err(RealtimeError::write_failed(
                            Arc::new(RealtimeError::NotConnected),
                            DeliveryCertainty::NotAttempted,
                        ));
                    }
                    let active = Arc::clone(active);
                    Self::sync_liveness(&core, &self.liveness_tx);
                    active
                }
            }
        };

        let mut rollback_guard = PendingGracefulEndGuard {
            generation: Some(Arc::clone(&active_arc)),
            core: Arc::clone(&self.core),
            liveness_tx: self.liveness_tx.clone(),
        };
        match op(Arc::clone(&active_arc.session)).await {
            Ok(true) => {
                active_arc.commit_graceful_end();
                rollback_guard.generation = None;
                let effects = {
                    let mut core = self.core.write().await;
                    let effects = core.cancel_planned_for_generation(active_arc.id);
                    Self::sync_liveness(&core, &self.liveness_tx);
                    effects
                };
                self.execute_effects(effects).await;
                Ok(true)
            }
            Ok(false) => {
                drop(rollback_guard);
                Ok(false)
            }
            Err(err) => {
                drop(rollback_guard);
                Err(wrap_non_expired_write_error(err, DeliveryCertainty::Indeterminate))
            }
        }
    }

    /// Finalize a generation that already ended gracefully once its event queue
    /// has been drained to EOF. Returns `true` when this call transitioned
    /// `gen_id` into `Terminal`.
    pub(crate) async fn finalize_graceful_end(&self, gen_id: u64) -> bool {
        let (finalized, effects) = {
            let mut core = self.core.write().await;
            let out = core.finalize_graceful_end(gen_id);
            Self::sync_liveness(&core, &self.liveness_tx);
            out
        };
        self.execute_effects(effects).await;
        finalized
    }
}
