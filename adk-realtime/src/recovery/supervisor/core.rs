//! Pure algebraic state machines (`GenerationPhase` and `SupervisorCore`) and
//! `#[must_use]` effect commands for [`super::RecoverySupervisor`].
//!
//! All state transitions in this module execute synchronously without spawning
//! tasks, sleeping, or awaiting provider I/O; side effects are returned as
//! [`SupervisorEffect`] commands for the async shell in [`super`] to interpret
//! outside locks.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::error::{RealtimeError, Result};
use crate::events::{ServerEvent, ToolResponse};
use crate::recovery::{
    RealtimeRecovery, RecoveredSession, RecoveryCause, RecoveryContinuity, RecoveryDisposition,
    RecoveryPolicy, TransportLiveness,
};
use crate::session::{RealtimeSession, ToolDelivery};

/// Transport status projection of the supervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum TransportStatus {
    #[default]
    Uninitialized,
    Healthy,
    Recovering,
    GracefulClosing,
    Closed,
    Exhausted,
}

/// Closed algebraic lifecycle phase of a single [`SessionGeneration`].
///
/// Replaces four separate primitives (`WriteGate`, `graceful_end`,
/// `graceful_end_pending`, `graceful_end_notify`) so illegal boolean
/// combinations are unrepresentable at compile time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GenerationPhase {
    /// Active generation admitting writes.
    Open,
    /// Caller-initiated `complete_silently()` or `suspend_detached()` awaiting
    /// provider I/O; blocks concurrent writes and cutovers, rolling back to
    /// `Open` on `Ok(false)`, `Err`, or cancellation drop.
    GracefulEndPending,
    /// Committed clean end (absorbing terminal).
    GracefulEnded,
    /// Write gate closed on failure, break-before-make detach, or explicit
    /// supervisor close (absorbing terminal).
    Failed,
}

/// Pure input events driving [`step_generation_phase`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GenerationEvent {
    BeginGracefulEnd,
    AbortGracefulEnd,
    CommitGracefulEnd,
    Fail,
}

/// Pure total transition function for [`GenerationPhase`].
///
/// Returns `(next_phase, applied)` where `applied` reports whether the event
/// produced a meaningful state change (for example, claiming `Open -> GracefulEndPending`).
pub(crate) fn step_generation_phase(
    phase: GenerationPhase,
    event: GenerationEvent,
) -> (GenerationPhase, bool) {
    use GenerationEvent::*;
    use GenerationPhase::*;

    match (phase, event) {
        (Open, BeginGracefulEnd) => (GracefulEndPending, true),
        (Open, AbortGracefulEnd) => (Open, false),
        (Open, CommitGracefulEnd) => (GracefulEnded, true),
        (Open, Fail) => (Failed, true),

        (GracefulEndPending, BeginGracefulEnd) => (GracefulEndPending, false),
        (GracefulEndPending, AbortGracefulEnd) => (Open, true),
        (GracefulEndPending, CommitGracefulEnd) => (GracefulEnded, true),
        (GracefulEndPending, Fail) => (Failed, true),

        // Absorbing terminals: neither GracefulEnded nor Failed can ever reopen or flip.
        (GracefulEnded, BeginGracefulEnd | AbortGracefulEnd | CommitGracefulEnd | Fail) => {
            (GracefulEnded, false)
        }
        (Failed, BeginGracefulEnd | AbortGracefulEnd | CommitGracefulEnd | Fail) => (Failed, false),
    }
}

/// A session generation paired with its monotonic ID, continuity, shared
/// [`CallLedger`], and [`GenerationPhase`] watch channel.
#[derive(Clone)]
pub(crate) struct SessionGeneration {
    pub(crate) id: u64,
    pub(crate) session: Arc<dyn RealtimeSession>,
    pub(crate) continuity: Option<RecoveryContinuity>,
    /// Snapshot of `SupervisorCore::reconnected_epoch` when this generation was published.
    pub(crate) reconnected_epoch: u64,
    /// Shared replay-suppression ledger (same `Arc` across `Resumed`, fresh on `Reconnected`).
    pub(crate) call_ledger: SharedCallLedger,
    phase_tx: Arc<tokio::sync::watch::Sender<GenerationPhase>>,
}

impl SessionGeneration {
    #[cfg(test)]
    pub fn new(id: u64, session: Arc<dyn RealtimeSession>) -> Self {
        Self::with_continuity(id, session, None, 0)
    }

    #[cfg(test)]
    pub fn with_continuity(
        id: u64,
        session: Arc<dyn RealtimeSession>,
        continuity: Option<RecoveryContinuity>,
        reconnected_epoch: u64,
    ) -> Self {
        Self::with_continuity_and_ledger(
            id,
            session,
            continuity,
            reconnected_epoch,
            Arc::new(parking_lot::Mutex::new(CallLedger::default())),
        )
    }

    pub(crate) fn with_continuity_and_ledger(
        id: u64,
        session: Arc<dyn RealtimeSession>,
        continuity: Option<RecoveryContinuity>,
        reconnected_epoch: u64,
        call_ledger: SharedCallLedger,
    ) -> Self {
        let (phase_tx, _) = tokio::sync::watch::channel(GenerationPhase::Open);
        Self {
            id,
            session,
            continuity,
            reconnected_epoch,
            call_ledger,
            phase_tx: Arc::new(phase_tx),
        }
    }

    pub(crate) fn phase(&self) -> GenerationPhase {
        *self.phase_tx.borrow()
    }

    fn apply_event(&self, event: GenerationEvent) -> bool {
        let mut applied = false;
        self.phase_tx.send_if_modified(|current| {
            let (next, did_apply) = step_generation_phase(*current, event);
            applied = did_apply;
            if *current != next {
                *current = next;
                true
            } else {
                false
            }
        });
        applied
    }

    pub fn fail(&self) -> bool {
        self.apply_event(GenerationEvent::Fail)
    }

    pub fn is_writable(&self) -> bool {
        self.phase() == GenerationPhase::Open && !self.session.is_gracefully_ended()
    }

    pub fn is_graceful_end_pending(&self) -> bool {
        self.phase() == GenerationPhase::GracefulEndPending
    }

    pub fn begin_graceful_end_pending(&self) -> bool {
        self.apply_event(GenerationEvent::BeginGracefulEnd)
    }

    pub fn clear_graceful_end_pending(&self) {
        let _ = self.apply_event(GenerationEvent::AbortGracefulEnd);
    }

    pub fn commit_graceful_end(&self) {
        let _ = self.apply_event(GenerationEvent::CommitGracefulEnd);
    }

    pub fn is_graceful_end(&self) -> bool {
        self.phase() == GenerationPhase::GracefulEnded
    }

    pub async fn wait_graceful_end_pending(&self) {
        if self.phase() != GenerationPhase::GracefulEndPending {
            return;
        }
        let mut rx = self.phase_tx.subscribe();
        let _ = rx.wait_for(|phase| *phase != GenerationPhase::GracefulEndPending).await;
    }
}

impl std::fmt::Debug for SessionGeneration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionGeneration")
            .field("id", &self.id)
            .field("session_id", &self.session.session_id())
            .field("phase", &self.phase())
            .field("writable", &self.is_writable())
            .finish()
    }
}

#[derive(Clone)]
pub(crate) struct FailureReport {
    pub(crate) generation: u64,
    pub(crate) cause: RecoveryCause,
}

pub(crate) fn parse_duration_string(s: &str) -> Option<Duration> {
    let s = s.trim();
    let secs = if let Some(stripped) = s.strip_suffix("ms") {
        let ms = stripped.trim().parse::<f64>().ok()?;
        ms / 1000.0
    } else if let Some(stripped) = s.strip_suffix('s') {
        stripped.trim().parse::<f64>().ok()?
    } else if let Some(stripped) = s.strip_suffix('m') {
        let m = stripped.trim().parse::<f64>().ok()?;
        m * 60.0
    } else {
        s.parse::<f64>().ok()?
    };

    if secs.is_finite() && (0.0..=86400.0 * 365.0).contains(&secs) {
        Some(Duration::from_secs_f64(secs))
    } else {
        None
    }
}

/// Fixed log category for a `RealtimeError`.
///
/// Variant payloads carry server-controlled text, so logs must never render
/// the full error Display (CWE-532). The match is exhaustive on purpose: a
/// new variant fails compilation until it is categorized.
pub fn error_category(err: &RealtimeError) -> &'static str {
    match err {
        RealtimeError::ConnectionError(_) => "connection",
        RealtimeError::MessageError(_) => "message",
        RealtimeError::Protocol(_) => "protocol",
        RealtimeError::AuthError(_) => "auth",
        RealtimeError::NotConnected => "not-connected",
        RealtimeError::SessionClosed => "session-closed",
        RealtimeError::InteractionExpired => "interaction-expired",
        RealtimeError::NotQuiescent => "not-quiescent",
        RealtimeError::ConfigError(_) => "config",
        RealtimeError::AudioFormatError(_) => "audio-format",
        RealtimeError::ToolError(_) => "tool",
        RealtimeError::OutputBlocked { .. } => "output-blocked",
        RealtimeError::SpendRefused(_) => "spend-refused",
        RealtimeError::ProviderRefused { .. } => "provider-refused",
        RealtimeError::ServerError { .. } => "server",
        RealtimeError::Timeout(_) => "timeout",
        RealtimeError::SerializationError(_) => "serialization",
        RealtimeError::ProviderError(_) => "provider",
        RealtimeError::IoError(_) => "io",
        RealtimeError::OpusCodecError(_) => "opus-codec",
        RealtimeError::WebRTCError(_) => "webrtc",
        RealtimeError::LiveKitError(_) => "livekit",
        #[cfg(feature = "livekit")]
        RealtimeError::LiveKitNativeError(_) => "livekit-native",
        RealtimeError::WriteFailed { .. } => "write-failed",
    }
}

/// Short protocol code for a terminal-teardown error, when the variant
/// carries one. Empty otherwise; the free-form message is never logged.
pub(super) fn error_server_code(err: &RealtimeError) -> &str {
    match err {
        RealtimeError::ServerError { code, .. } => code,
        _ => "",
    }
}

pub(super) fn cause_is_interaction_expired(cause: &RecoveryCause) -> bool {
    matches!(
        cause,
        RecoveryCause::ReadFailed(e) | RecoveryCause::WriteFailed(e)
            if matches!(e.as_ref(), RealtimeError::InteractionExpired)
    )
}

/// Preserves fatal [`RealtimeError::InteractionExpired`] directly across both
/// initial and promoted fatal-cause classifications instead of burying it inside
/// a generic provider error string.
pub(super) fn fatal_cause_terminal_error(
    cause: &RecoveryCause,
    fallback_msg: &'static str,
) -> RealtimeError {
    if cause_is_interaction_expired(cause) {
        RealtimeError::InteractionExpired
    } else {
        RealtimeError::provider(fallback_msg)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ConfigSnapshot {
    pub(crate) config: crate::config::RealtimeConfig,
    pub(crate) revision: u64,
}

/// The outcome of a recovery or planned replacement transaction.
#[derive(Clone)]
pub(crate) enum RecoveryOutcome {
    /// A newly recovered session was successfully established and published.
    Recovered { session: Arc<dyn RealtimeSession>, continuity: RecoveryContinuity },
    /// A report for a stale/older generation than the currently active one.
    Stale(Arc<dyn RealtimeSession>),
    /// A report for a generation that was already terminally exhausted / handled.
    Exhausted,
}

#[allow(dead_code)]
impl RecoveryOutcome {
    #[inline]
    pub fn is_recovered(&self) -> bool {
        matches!(self, Self::Recovered { .. } | Self::Stale(_))
    }

    #[inline]
    pub fn session(&self) -> Option<&Arc<dyn RealtimeSession>> {
        match self {
            Self::Recovered { session, .. } => Some(session),
            Self::Stale(session) => Some(session),
            Self::Exhausted => None,
        }
    }
}

impl std::fmt::Debug for RecoveryOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Recovered { session, continuity } => f
                .debug_struct("Recovered")
                .field("session_id", &session.session_id())
                .field("continuity", continuity)
                .finish(),
            Self::Stale(session) => {
                f.debug_struct("Stale").field("session_id", &session.session_id()).finish()
            }
            Self::Exhausted => f.debug_struct("Exhausted").finish(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum ReplacementPhase {
    Planned { cause: RecoveryCause, deadline: tokio::time::Instant },
    Recovering { cause: RecoveryCause, deadline: tokio::time::Instant },
}

impl ReplacementPhase {
    pub fn is_recovering(&self) -> bool {
        matches!(self, Self::Recovering { .. })
    }

    #[allow(dead_code)]
    pub fn kind(&self) -> AttemptKind {
        match self {
            Self::Planned { .. } => AttemptKind::Planned,
            Self::Recovering { .. } => AttemptKind::Recovering,
        }
    }

    pub fn cause(&self) -> &RecoveryCause {
        match self {
            Self::Planned { cause, .. } | Self::Recovering { cause, .. } => cause,
        }
    }

    pub fn deadline(&self) -> tokio::time::Instant {
        match self {
            Self::Planned { deadline, .. } | Self::Recovering { deadline, .. } => *deadline,
        }
    }

    pub fn remaining_duration(&self) -> Duration {
        self.deadline().saturating_duration_since(tokio::time::Instant::now())
    }

    pub fn context_deadline(&self) -> std::time::Instant {
        std::time::Instant::now()
            .checked_add(self.remaining_duration())
            .unwrap_or_else(std::time::Instant::now)
    }
}

/// A supervisor-owned replacement transaction (planned or reactive).
pub(crate) struct ReplacementTxn {
    pub(crate) id: u64,
    pub(crate) _target_generation_id: u64,
    pub(crate) phase: parking_lot::Mutex<ReplacementPhase>,
    pub(crate) cancel_token: CancellationToken,
    pub(crate) outcome_tx: tokio::sync::watch::Sender<Option<Result<RecoveryOutcome>>>,
    pub(crate) outcome_rx: tokio::sync::watch::Receiver<Option<Result<RecoveryOutcome>>>,
}

impl ReplacementTxn {
    pub fn new(id: u64, target_generation_id: u64, phase: ReplacementPhase) -> Self {
        let (outcome_tx, outcome_rx) = tokio::sync::watch::channel(None);
        Self {
            id,
            _target_generation_id: target_generation_id,
            phase: parking_lot::Mutex::new(phase),
            cancel_token: CancellationToken::new(),
            outcome_tx,
            outcome_rx,
        }
    }

    pub fn snapshot_phase(&self) -> ReplacementPhase {
        self.phase.lock().clone()
    }

    pub fn update_phase(&self, new_phase: ReplacementPhase) {
        *self.phase.lock() = new_phase;
    }
}

#[derive(Debug, Clone)]
pub(crate) enum TerminalReason {
    ExplicitClose,
    Exhausted { terminal_error: Option<RealtimeError> },
}

pub(super) fn terminal_error_projection(reason: &TerminalReason) -> RealtimeError {
    match reason {
        TerminalReason::ExplicitClose => RealtimeError::SessionClosed,
        TerminalReason::Exhausted { terminal_error: Some(RealtimeError::InteractionExpired) } => {
            RealtimeError::InteractionExpired
        }
        TerminalReason::Exhausted { .. } => RealtimeError::provider("session exhausted"),
    }
}

fn terminal_recovery_outcome(reason: &TerminalReason) -> Result<RecoveryOutcome> {
    match reason {
        TerminalReason::ExplicitClose => Err(RealtimeError::SessionClosed),
        TerminalReason::Exhausted { terminal_error: Some(RealtimeError::InteractionExpired) } => {
            Err(RealtimeError::InteractionExpired)
        }
        TerminalReason::Exhausted { .. } => Ok(RecoveryOutcome::Exhausted),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttemptTransition {
    Published,
    KeepServing,
    RetryRecovering,
    Terminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttemptKind {
    Planned,
    Recovering,
}

#[derive(Debug, Clone)]
pub(crate) struct AttemptBudget {
    kind: AttemptKind,
    attempt_idx: u32,
    max_attempts: u32,
}

impl AttemptBudget {
    pub fn new(kind: AttemptKind, max_attempts: u32) -> Self {
        Self { kind, attempt_idx: 0, max_attempts }
    }

    pub fn kind(&self) -> AttemptKind {
        self.kind
    }

    pub fn max_attempts(&self) -> u32 {
        self.max_attempts
    }

    pub fn is_at_limit(&self) -> bool {
        self.attempt_idx >= self.max_attempts
    }

    pub fn next_attempt(&mut self) -> Option<NonZeroU32> {
        if self.attempt_idx < self.max_attempts {
            self.attempt_idx += 1;
            NonZeroU32::new(self.attempt_idx)
        } else {
            None
        }
    }

    pub fn promote_to_recovering(&mut self, max_attempts: u32) {
        self.kind = AttemptKind::Recovering;
        self.attempt_idx = 0;
        self.max_attempts = max_attempts;
    }

    pub fn compute_backoff(
        &self,
        policy: &RecoveryPolicy,
        deadline: tokio::time::Instant,
    ) -> Duration {
        let base_delay = policy.initial_delay();
        let factor = 2u32.checked_pow(self.attempt_idx.saturating_sub(1)).unwrap_or(u32::MAX);
        let uncapped = base_delay.saturating_mul(factor).min(policy.max_delay());
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        uncapped.min(remaining)
    }
}

pub(crate) struct AttemptContext<'a> {
    pub(crate) originating_gen_id: u64,
    pub(crate) kind: AttemptKind,
    pub(crate) attempt_idx: u32,
    pub(crate) max_attempts: u32,
    pub(crate) expected_revision: Option<u64>,
    pub(crate) recovery_impl: Option<&'a dyn RealtimeRecovery>,
}

impl<'a> AttemptContext<'a> {
    pub fn is_exhausted(&self) -> bool {
        self.kind == AttemptKind::Recovering && self.attempt_idx >= self.max_attempts
    }
}

/// Active mode of a live (non-terminal, initialized) supervisor epoch.
pub(crate) enum LiveMode {
    Serving { planned: Option<Arc<ReplacementTxn>> },
    Recovering { txn: Arc<ReplacementTxn> },
}

impl LiveMode {
    pub(crate) fn cancel_token(&self) -> Option<CancellationToken> {
        match self {
            Self::Serving { planned } => planned.as_ref().map(|p| p.cancel_token.clone()),
            Self::Recovering { txn } => Some(txn.cancel_token.clone()),
        }
    }
}

/// Product factored out of `Serving` and `Recovering` so `generation` and
/// non-nullable `ledger` stay resident across in-place `Serving -> Recovering`
/// transitions without `Option::take` or `.carry()`.
pub(crate) struct LiveEpoch {
    pub(crate) generation: Arc<SessionGeneration>,
    pub(crate) ledger: EpochLedger,
    pub(crate) mode: LiveMode,
}

/// Closed algebraic state machine for supervisor transport lifecycle.
pub(crate) enum ManagedState {
    Uninitialized,
    Live(LiveEpoch),
    Terminal { reason: TerminalReason, _last_generation: Option<Arc<SessionGeneration>> },
}

#[allow(dead_code)]
impl ManagedState {
    #[inline]
    pub fn is_serving(&self) -> bool {
        matches!(self, Self::Live(LiveEpoch { mode: LiveMode::Serving { .. }, .. }))
    }

    #[inline]
    pub fn is_recovering(&self) -> bool {
        matches!(self, Self::Live(LiveEpoch { mode: LiveMode::Recovering { .. }, .. }))
    }

    #[inline]
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Terminal { .. })
    }

    #[inline]
    pub fn active_generation(&self) -> Option<&Arc<SessionGeneration>> {
        match self {
            Self::Live(LiveEpoch { generation, mode: LiveMode::Serving { .. }, .. }) => {
                Some(generation)
            }
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn call_ledger(&self) -> Option<SharedCallLedger> {
        match self {
            Self::Live(live) => Some(live.ledger.shared()),
            Self::Uninitialized | Self::Terminal { .. } => None,
        }
    }
}

/// Pure side-effect commands emitted by [`SupervisorCore`] and interpreted
/// outside locks by [`super::RecoverySupervisor`].
#[must_use]
pub(crate) enum SupervisorEffect {
    /// Cancel a superseded or aborted planned/reactive replacement transaction.
    CancelPlanned(CancellationToken),
    /// Broadcast a newly published generation ID (or `u64::MAX` on explicit close).
    BroadcastGeneration(u64),
    /// Deliver a final `RecoveryOutcome` to waiters on a `ReplacementTxn`.
    PublishTxnOutcome {
        outcome_tx: tokio::sync::watch::Sender<Option<Result<RecoveryOutcome>>>,
        outcome: Result<RecoveryOutcome>,
    },
    /// Spawn bounded background `close()` on a superseded active/failed session.
    CloseSessionBackground(Arc<dyn RealtimeSession>),
    /// Await bounded `close()` synchronously during explicit `supervisor.close()`.
    CloseSessionBlocking(Arc<dyn RealtimeSession>),
    /// Bounded detach-then-close retirement of an unpublished candidate session.
    RetireCandidate(Arc<dyn RealtimeSession>),
    /// Spawn the replacement worker task for `(originating_gen, txn)`.
    SpawnReplacementWorker { originating_gen: Arc<SessionGeneration>, txn: Arc<ReplacementTxn> },
}

/// Suspension functor shared by all supervisor transitions that may pause
/// until a `GracefulEndPending` generation settles.
pub(super) enum Step<T> {
    WaitGracefulEnd(Arc<SessionGeneration>),
    Ready(T),
}

pub(super) enum TxnStep {
    Immediate(Result<RecoveryOutcome>),
    Await { txn: Arc<ReplacementTxn>, effects: Vec<SupervisorEffect> },
}

pub(super) enum CandidateGuardDirective {
    None,
    Disarm,
    MarkDetachFirst,
}

pub(super) struct AttemptDecision {
    pub(super) transition: AttemptTransition,
    pub(super) guard_directive: CandidateGuardDirective,
    pub(super) effects: Vec<SupervisorEffect>,
}

/// Maximum number of tool call IDs retained in [`CallLedger`] for replay suppression.
pub(crate) const CALL_LEDGER_CAPACITY: usize = 128;

/// Wire write flavor recorded alongside a settled tool answer so `Reanswer`
/// replays through the exact same session method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolWriteKind {
    /// Immediate response (`send_tool_response_checked`); caller owns turn state.
    Response,
    /// Batched output (`send_tool_output_checked`); pairs with `respond_after_tools`.
    OutputOnly,
}

/// Outbound tool write command enclosing its own wire method and failure-flag semantics.
#[derive(Debug, Clone)]
pub(crate) struct ToolWrite {
    pub(crate) kind: ToolWriteKind,
    pub(crate) response: ToolResponse,
}

impl PartialEq for ToolWrite {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.response.call_id == other.response.call_id
            && self.response.output == other.response.output
            && self.response.scheduling == other.response.scheduling
    }
}

impl ToolWrite {
    pub(crate) fn response(response: ToolResponse) -> Self {
        Self { kind: ToolWriteKind::Response, response }
    }

    pub(crate) fn output_only(call_id: impl Into<String>, output: serde_json::Value) -> Self {
        Self {
            kind: ToolWriteKind::OutputOnly,
            response: ToolResponse { call_id: call_id.into(), output, scheduling: None },
        }
    }

    pub(crate) fn call_id(&self) -> &str {
        &self.response.call_id
    }

    pub(crate) fn marks_output_failed_on_err(&self) -> bool {
        matches!(self.kind, ToolWriteKind::OutputOnly)
    }

    pub(crate) async fn send(&self, session: &dyn RealtimeSession) -> Result<ToolDelivery> {
        match self.kind {
            ToolWriteKind::Response => {
                session.send_tool_response_checked(self.response.clone()).await
            }
            ToolWriteKind::OutputOnly => {
                session.send_tool_output_checked(self.response.clone()).await
            }
        }
    }
}

/// Pure outcome produced by [`CallLedger::classify_event`].
#[must_use]
#[derive(Debug)]
pub(crate) enum LedgerOutcome {
    Forward(ServerEvent),
    SuppressDuplicate { call_id: String },
    Reanswer(ToolWrite),
}

/// Shared synchronous handle to a generation's [`CallLedger`].
pub(crate) type SharedCallLedger = Arc<parking_lot::Mutex<CallLedger>>;

/// Non-nullable RAII owner stored inside [`LiveEpoch`].
///
/// Overwriting `live.ledger = EpochLedger::new()` (cold reconnect) or dropping
/// [`ManagedState::Live`] (terminal transition) transitions the retired
/// ledger to [`CallLedger::Sealed`], freeing resident entries and rejecting
/// late writes from stale tasks by ownership alone.
pub(crate) struct EpochLedger(SharedCallLedger);

impl EpochLedger {
    pub(crate) fn new() -> Self {
        Self(Arc::new(parking_lot::Mutex::new(CallLedger::default())))
    }

    #[cfg(test)]
    pub(crate) fn with_capacity(cap: usize) -> Self {
        Self(Arc::new(parking_lot::Mutex::new(CallLedger::with_capacity(cap))))
    }

    pub(crate) fn shared(&self) -> SharedCallLedger {
        Arc::clone(&self.0)
    }

    /// Construct a [`SessionGeneration`] bound to this ledger's exact
    /// [`SharedCallLedger`] handle so [`LiveEpoch`] and `SessionGeneration`
    /// cannot drift apart.
    pub(crate) fn bind_generation(
        &self,
        id: u64,
        session: Arc<dyn RealtimeSession>,
        continuity: Option<RecoveryContinuity>,
        reconnected_epoch: u64,
    ) -> Arc<SessionGeneration> {
        Arc::new(SessionGeneration::with_continuity_and_ledger(
            id,
            session,
            continuity,
            reconnected_epoch,
            self.shared(),
        ))
    }
}

impl Drop for EpochLedger {
    fn drop(&mut self) {
        *self.0.lock() = CallLedger::Sealed;
    }
}

/// Decision returned by [`CallLedger::admit`] when a provider delivers `FunctionCallDone`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CallAdmission {
    /// First time seeing this `call_id`: deliver it for authorization and execution.
    /// Carries the linear capability `claim_seq` minted for this admission when open and non-empty.
    Deliver { claim_seq: Option<u64> },
    /// Replay of a call still in flight: suppress it so it runs at most once.
    Duplicate,
    /// Replay of an already-answered call: resend its recorded write without re-running.
    Reanswer(ToolWrite),
}

/// Tracks whether an `InFlight` claim has already been exclusively leased to an
/// execution task (`Leased`) or is still awaiting its owner (`Unleased`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaimOwner {
    Unleased,
    Leased,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CallSlot {
    /// Holds the unique capability sequence `claim_seq` minted by [`CallLedger::admit`]
    /// and its exclusive lease ownership state.
    InFlight { claim_seq: u64, owner: ClaimOwner },
    /// Monotone terminal value for this `call_id` (first-write-wins).
    Answered { seq: u64, write: ToolWrite },
}

/// Bounded monotone join-semilattice ledger tracking in-flight and settled tool calls.
///
/// Uses a single `HashMap<Box<str>, CallSlot>` keyed by monotonic `next_seq` so:
/// - only the execution task holding `claim_seq` can roll back an `InFlight` slot
///   prior to computing an output;
/// - eviction selects the lexicographic `(bool, u64)` minimum (`Answered` before
///   `InFlight`, oldest `seq` first) in one pass with zero `VecDeque` sync state;
/// - `cancel_one` and `rollback_claim` run in $O(1)$.
#[derive(Debug)]
pub(crate) enum CallLedger {
    Open { next_seq: u64, calls: HashMap<Box<str>, CallSlot>, cap: usize },
    Sealed,
}

impl Default for CallLedger {
    fn default() -> Self {
        Self::with_capacity(CALL_LEDGER_CAPACITY)
    }
}

fn evict_one_if_full(calls: &mut HashMap<Box<str>, CallSlot>, cap: usize) {
    if calls.len() < cap {
        return;
    }
    let victim = calls
        .iter()
        .min_by_key(|(_, slot)| match slot {
            CallSlot::Answered { seq, .. } => (false, *seq),
            CallSlot::InFlight { claim_seq, .. } => (true, *claim_seq),
        })
        .map(|(k, _)| k.clone());
    if let Some(key) = victim {
        calls.remove(&key);
    }
}

impl CallLedger {
    pub(crate) fn with_capacity(cap: usize) -> Self {
        Self::Open { next_seq: 0, calls: HashMap::new(), cap: cap.max(1) }
    }

    /// Pure event classification with zero I/O, logging, or task spawning.
    pub(crate) fn classify_event(&mut self, event: ServerEvent) -> LedgerOutcome {
        match &event {
            ServerEvent::ToolCallCancelled { call_ids } => {
                for id in call_ids {
                    self.cancel_one(id.as_str());
                }
                LedgerOutcome::Forward(event)
            }
            ServerEvent::FunctionCallDone { call_id, .. } => match self.admit(call_id) {
                CallAdmission::Deliver { .. } => LedgerOutcome::Forward(event),
                CallAdmission::Duplicate => {
                    LedgerOutcome::SuppressDuplicate { call_id: call_id.clone() }
                }
                CallAdmission::Reanswer(write) => LedgerOutcome::Reanswer(write),
            },
            _ => LedgerOutcome::Forward(event),
        }
    }

    pub(crate) fn admit(&mut self, call_id: &str) -> CallAdmission {
        let Self::Open { next_seq, calls, cap } = self else {
            return CallAdmission::Deliver { claim_seq: None };
        };
        if call_id.is_empty() {
            return CallAdmission::Deliver { claim_seq: None };
        }
        match calls.get(call_id) {
            Some(CallSlot::InFlight { .. }) => CallAdmission::Duplicate,
            Some(CallSlot::Answered { write, .. }) => CallAdmission::Reanswer(write.clone()),
            None => {
                evict_one_if_full(calls, *cap);
                let claim_seq = *next_seq;
                *next_seq += 1;
                calls.insert(
                    call_id.into(),
                    CallSlot::InFlight { claim_seq, owner: ClaimOwner::Unleased },
                );
                CallAdmission::Deliver { claim_seq: Some(claim_seq) }
            }
        }
    }

    /// Exclusively transfers lease ownership of an `Unleased` `InFlight` claim.
    ///
    /// Returns `Some(claim_seq)` strictly once per admitted call; subsequent callers,
    /// absent/answered calls, and sealed ledgers receive `None`.
    pub(crate) fn take_lease(&mut self, call_id: &str) -> Option<u64> {
        let Self::Open { calls, .. } = self else {
            return None;
        };
        if let Some(CallSlot::InFlight { claim_seq, owner: owner @ ClaimOwner::Unleased }) =
            calls.get_mut(call_id)
        {
            *owner = ClaimOwner::Leased;
            Some(*claim_seq)
        } else {
            None
        }
    }

    fn commit_answer(&mut self, write: ToolWrite, insert_if_missing: bool) {
        let Self::Open { next_seq, calls, cap } = self else {
            return;
        };
        let call_id = write.call_id();
        if call_id.is_empty() {
            return;
        }
        match calls.get_mut(call_id) {
            // 2-tier sub-lattice: ConfirmationPending < Final. Upgrade when a held
            // call resumes with its real answer; keep first-write-wins otherwise.
            Some(CallSlot::Answered { seq, write: prev })
                if adk_core::is_confirmation_pending(&prev.response.output)
                    && !adk_core::is_confirmation_pending(&write.response.output) =>
            {
                *seq = *next_seq;
                *next_seq += 1;
                *prev = write;
            }
            Some(slot @ CallSlot::InFlight { .. }) => {
                let seq = *next_seq;
                *next_seq += 1;
                *slot = CallSlot::Answered { seq, write };
            }
            None if insert_if_missing => {
                let key: Box<str> = call_id.into();
                evict_one_if_full(calls, *cap);
                let seq = *next_seq;
                *next_seq += 1;
                calls.insert(key, CallSlot::Answered { seq, write });
            }
            Some(CallSlot::Answered { .. }) | None => {}
        }
    }

    /// Record a confirmed wire-sent output (first-write-wins, upgrading
    /// `ConfirmationPending` to `Final`, inserting if absent).
    pub(crate) fn answer(&mut self, write: ToolWrite) {
        self.commit_answer(write, true);
    }

    /// CALM monotone join: once an `InFlight` call has computed a [`ToolWrite`],
    /// promote it to `Answered` even if the immediate transport write failed
    /// during recovery so a warm-resume replay re-answers instead of re-executing.
    pub(crate) fn answer_in_flight(&mut self, write: ToolWrite) {
        self.commit_answer(write, false);
    }

    /// Promotes `call_id` from `InFlight` to `Answered` strictly when open and
    /// carrying the matching unforgeable `claim_seq` capability.
    pub(crate) fn answer_claim(&mut self, claim_seq: u64, write: ToolWrite) {
        let Self::Open { next_seq, calls, .. } = self else {
            return;
        };
        let call_id = write.call_id();
        if call_id.is_empty() {
            return;
        }
        if let Some(slot) = calls.get_mut(call_id)
            && matches!(slot, CallSlot::InFlight { claim_seq: s, .. } if *s == claim_seq)
        {
            let seq = *next_seq;
            *next_seq += 1;
            *slot = CallSlot::Answered { seq, write };
        }
    }

    fn remove_if(&mut self, call_id: &str, pred: impl FnOnce(&CallSlot) -> bool) {
        let Self::Open { calls, .. } = self else {
            return;
        };
        if calls.get(call_id).is_some_and(pred) {
            calls.remove(call_id);
        }
    }

    /// Removes `call_id` strictly when open, still `InFlight`, and carrying
    /// the matching unforgeable `claim_seq` capability.
    pub(crate) fn rollback_claim(&mut self, call_id: &str, claim_seq: u64) {
        self.remove_if(
            call_id,
            |slot| matches!(slot, CallSlot::InFlight { claim_seq: s, .. } if *s == claim_seq),
        );
    }

    pub(crate) fn cancel_one(&mut self, call_id: &str) {
        self.remove_if(call_id, |_| true);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Open { calls, .. } => calls.len(),
            Self::Sealed => 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_sealed(&self) -> bool {
        matches!(self, Self::Sealed)
    }

    #[cfg(test)]
    pub(crate) fn slot(&self, call_id: &str) -> Option<&CallSlot> {
        match self {
            Self::Open { calls, .. } => calls.get(call_id),
            Self::Sealed => None,
        }
    }
}

/// Pure synchronous supervisor state machine protected under one `RwLock`.
pub(crate) struct SupervisorCore {
    pub(crate) state: ManagedState,
    pub(crate) config: ConfigSnapshot,
    pub(crate) next_generation_id: u64,
    pub(crate) next_txn_id: u64,
    pub(crate) reconnected_epoch: Arc<AtomicU64>,
}

impl SupervisorCore {
    pub fn advance_reconnected_epoch(&self) -> u64 {
        self.reconnected_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn liveness(&self) -> TransportLiveness {
        match &self.state {
            ManagedState::Uninitialized => TransportLiveness::Uninitialized,
            ManagedState::Live(live) => match &live.mode {
                LiveMode::Serving { .. } => match live.generation.phase() {
                    GenerationPhase::Open => {
                        if live.generation.session.is_gracefully_ended() {
                            TransportLiveness::GracefulClosing { generation: live.generation.id }
                        } else {
                            TransportLiveness::Healthy { generation: live.generation.id }
                        }
                    }
                    GenerationPhase::GracefulEndPending | GenerationPhase::GracefulEnded => {
                        TransportLiveness::GracefulClosing { generation: live.generation.id }
                    }
                    GenerationPhase::Failed => {
                        TransportLiveness::Recovering { generation: live.generation.id }
                    }
                },
                LiveMode::Recovering { .. } => {
                    TransportLiveness::Recovering { generation: live.generation.id }
                }
            },
            ManagedState::Terminal { reason, .. } => match reason {
                TerminalReason::ExplicitClose => TransportLiveness::Closed,
                TerminalReason::Exhausted { .. } => TransportLiveness::Exhausted,
            },
        }
    }

    pub fn status(&self) -> TransportStatus {
        match self.liveness() {
            TransportLiveness::Uninitialized => TransportStatus::Uninitialized,
            TransportLiveness::Healthy { .. } => TransportStatus::Healthy,
            TransportLiveness::Recovering { .. } => TransportStatus::Recovering,
            TransportLiveness::GracefulClosing { .. } => TransportStatus::GracefulClosing,
            TransportLiveness::Closed => TransportStatus::Closed,
            TransportLiveness::Exhausted => TransportStatus::Exhausted,
        }
    }

    pub fn get_active_generation(&self) -> Result<SessionGeneration> {
        match &self.state {
            ManagedState::Uninitialized => Err(RealtimeError::NotConnected),
            ManagedState::Live(live) => Ok((*live.generation).clone()),
            ManagedState::Terminal { reason, .. } => Err(terminal_error_projection(reason)),
        }
    }

    pub fn admit_write(&self) -> Result<SessionGeneration> {
        match &self.state {
            ManagedState::Uninitialized
            | ManagedState::Live(LiveEpoch { mode: LiveMode::Recovering { .. }, .. }) => {
                Err(RealtimeError::NotConnected)
            }
            ManagedState::Live(LiveEpoch {
                generation, mode: LiveMode::Serving { .. }, ..
            }) => {
                if generation.is_writable() {
                    Ok((**generation).clone())
                } else {
                    Err(RealtimeError::NotConnected)
                }
            }
            ManagedState::Terminal { reason, .. } => Err(terminal_error_projection(reason)),
        }
    }

    fn install_serving(
        &mut self,
        session: Arc<dyn RealtimeSession>,
        continuity: Option<RecoveryContinuity>,
    ) -> Arc<SessionGeneration> {
        let next_gen = self.next_generation_id;
        self.next_generation_id += 1;
        let epoch = if continuity == Some(RecoveryContinuity::Reconnected) {
            self.advance_reconnected_epoch()
        } else {
            self.reconnected_epoch.load(Ordering::Acquire)
        };
        match &mut self.state {
            ManagedState::Live(live) => {
                if continuity != Some(RecoveryContinuity::Resumed) {
                    // Overwriting drops the retired `EpochLedger`, sealing it automatically.
                    live.ledger = EpochLedger::new();
                }
                let new_gen = live.ledger.bind_generation(next_gen, session, continuity, epoch);
                live.generation = Arc::clone(&new_gen);
                live.mode = LiveMode::Serving { planned: None };
                new_gen
            }
            ManagedState::Uninitialized | ManagedState::Terminal { .. } => {
                let ledger = EpochLedger::new();
                let new_gen = ledger.bind_generation(next_gen, session, continuity, epoch);
                self.state = ManagedState::Live(LiveEpoch {
                    generation: Arc::clone(&new_gen),
                    ledger,
                    mode: LiveMode::Serving { planned: None },
                });
                new_gen
            }
        }
    }

    pub fn set_initial_session(
        &mut self,
        session: Arc<dyn RealtimeSession>,
    ) -> Result<(SessionGeneration, Vec<SupervisorEffect>)> {
        if !matches!(self.state, ManagedState::Uninitialized) {
            return Err(RealtimeError::config(
                "cannot set initial session unless supervisor status is strictly Uninitialized",
            ));
        }
        let gen_item = self.install_serving(session, None);
        let gen_id = gen_item.id;
        Ok(((*gen_item).clone(), vec![SupervisorEffect::BroadcastGeneration(gen_id)]))
    }

    pub fn publish_serving(
        &mut self,
        session: Arc<dyn RealtimeSession>,
        failed_generation: Option<Arc<SessionGeneration>>,
        continuity: Option<RecoveryContinuity>,
    ) -> (Arc<SessionGeneration>, Vec<SupervisorEffect>) {
        let mut effects = Vec::with_capacity(3);
        let old_session = match &mut self.state {
            ManagedState::Live(live) => {
                if let Some(token) = live.mode.cancel_token() {
                    effects.push(SupervisorEffect::CancelPlanned(token));
                }
                Some(live.generation.session.clone())
            }
            ManagedState::Uninitialized | ManagedState::Terminal { .. } => {
                failed_generation.map(|g| g.session.clone())
            }
        };

        let new_gen = self.install_serving(session, continuity);
        effects.push(SupervisorEffect::BroadcastGeneration(new_gen.id));
        if let Some(old) = old_session {
            effects.push(SupervisorEffect::CloseSessionBackground(old));
        }
        (new_gen, effects)
    }

    pub fn publish_replacement(
        &mut self,
        new_session: Arc<dyn RealtimeSession>,
        expected_revision: u64,
    ) -> Result<(SessionGeneration, Vec<SupervisorEffect>)> {
        if self.config.revision != expected_revision {
            return Err(RealtimeError::config("stale config revision during publication"));
        }
        match &self.state {
            ManagedState::Terminal { .. } => return Err(RealtimeError::SessionClosed),
            ManagedState::Uninitialized => return Err(RealtimeError::NotConnected),
            ManagedState::Live(_) => {}
        }
        let (new_gen, effects) =
            self.publish_serving(new_session, None, Some(RecoveryContinuity::Reconnected));
        Ok(((*new_gen).clone(), effects))
    }

    pub(super) fn try_commit_resumption(
        &mut self,
        current_active_id: u64,
        queued_snapshot: &ConfigSnapshot,
        new_session: &Arc<dyn RealtimeSession>,
    ) -> Step<Result<(SessionGeneration, Vec<SupervisorEffect>)>> {
        if self.config.revision != queued_snapshot.revision {
            return Step::Ready(Err(RealtimeError::config(
                "stale config revision post-resumption connect",
            )));
        }
        match &self.state {
            ManagedState::Terminal { .. } => Step::Ready(Err(RealtimeError::SessionClosed)),
            ManagedState::Live(LiveEpoch {
                generation, mode: LiveMode::Serving { .. }, ..
            }) => {
                if generation.id != current_active_id {
                    return Step::Ready(Err(RealtimeError::provider(
                        "active generation changed during resumption",
                    )));
                }
                if generation.is_graceful_end_pending() {
                    return Step::WaitGracefulEnd(Arc::clone(generation));
                }
                if generation.is_graceful_end() || generation.session.is_gracefully_ended() {
                    return Step::Ready(Err(RealtimeError::SessionClosed));
                }
                let (new_gen, effects) = self.publish_serving(
                    Arc::clone(new_session),
                    None,
                    Some(RecoveryContinuity::Reconnected),
                );
                self.config.config = queued_snapshot.config.clone();
                self.config.revision = self.config.revision.wrapping_add(1);
                Step::Ready(Ok(((*new_gen).clone(), effects)))
            }
            ManagedState::Uninitialized
            | ManagedState::Live(LiveEpoch { mode: LiveMode::Recovering { .. }, .. }) => {
                Step::Ready(Err(RealtimeError::NotConnected))
            }
        }
    }

    pub(super) fn begin_planned_replacement(
        &mut self,
        report_generation: u64,
        cause: RecoveryCause,
        now: tokio::time::Instant,
        policy_window: Duration,
    ) -> Step<TxnStep> {
        match &mut self.state {
            ManagedState::Terminal { reason, .. } => {
                Step::Ready(TxnStep::Immediate(terminal_recovery_outcome(reason)))
            }
            ManagedState::Uninitialized => {
                Step::Ready(TxnStep::Immediate(Err(RealtimeError::NotConnected)))
            }
            ManagedState::Live(live) => match &mut live.mode {
                LiveMode::Recovering { .. } => {
                    if report_generation <= live.generation.id {
                        Step::Ready(TxnStep::Immediate(Ok(RecoveryOutcome::Stale(
                            live.generation.session.clone(),
                        ))))
                    } else {
                        Step::Ready(TxnStep::Immediate(Err(RealtimeError::NotConnected)))
                    }
                }
                LiveMode::Serving { planned } => {
                    if report_generation < live.generation.id {
                        return Step::Ready(TxnStep::Immediate(Ok(RecoveryOutcome::Stale(
                            live.generation.session.clone(),
                        ))));
                    }
                    if report_generation > live.generation.id {
                        return Step::Ready(TxnStep::Immediate(Err(RealtimeError::provider(
                            format!(
                                "invalid future generation report: reported {}, current is {}",
                                report_generation, live.generation.id
                            ),
                        ))));
                    }
                    if live.generation.is_graceful_end_pending() {
                        return Step::WaitGracefulEnd(Arc::clone(&live.generation));
                    }
                    if live.generation.is_graceful_end()
                        || live.generation.session.is_gracefully_ended()
                    {
                        return Step::Ready(TxnStep::Immediate(Ok(RecoveryOutcome::Stale(
                            live.generation.session.clone(),
                        ))));
                    }
                    if let Some(existing_planned) = planned {
                        return Step::Ready(TxnStep::Await {
                            txn: Arc::clone(existing_planned),
                            effects: Vec::new(),
                        });
                    }

                    let policy_deadline = now + policy_window;
                    let deadline = match &cause {
                        RecoveryCause::PlannedRotation { time_left: Some(dur_str) } => {
                            if let Some(provider_dur) = parse_duration_string(dur_str) {
                                let safety_margin = Duration::from_secs(2);
                                let min_window = Duration::from_millis(100);
                                let capped_dur = if provider_dur > safety_margin {
                                    provider_dur - safety_margin
                                } else {
                                    provider_dur.min(min_window)
                                };
                                policy_deadline.min(now + capped_dur)
                            } else {
                                policy_deadline
                            }
                        }
                        _ => policy_deadline,
                    };

                    let txn_id = self.next_txn_id;
                    self.next_txn_id += 1;
                    let active_arc = Arc::clone(&live.generation);
                    let break_before_make = active_arc
                        .session
                        .recovery()
                        .is_some_and(|r| r.requires_detach_before_attach());
                    if break_before_make {
                        active_arc.fail();
                        let phase = ReplacementPhase::Recovering { cause, deadline };
                        let txn = Arc::new(ReplacementTxn::new(txn_id, active_arc.id + 1, phase));
                        live.mode = LiveMode::Recovering { txn: Arc::clone(&txn) };
                        Step::Ready(TxnStep::Await {
                            txn: Arc::clone(&txn),
                            effects: vec![SupervisorEffect::SpawnReplacementWorker {
                                originating_gen: active_arc,
                                txn,
                            }],
                        })
                    } else {
                        let phase = ReplacementPhase::Planned { cause, deadline };
                        let txn = Arc::new(ReplacementTxn::new(txn_id, active_arc.id + 1, phase));
                        *planned = Some(Arc::clone(&txn));
                        Step::Ready(TxnStep::Await {
                            txn: Arc::clone(&txn),
                            effects: vec![SupervisorEffect::SpawnReplacementWorker {
                                originating_gen: active_arc,
                                txn,
                            }],
                        })
                    }
                }
            },
        }
    }

    pub(super) fn begin_reactive_recovery(
        &mut self,
        report: FailureReport,
        now: tokio::time::Instant,
        policy_window: Duration,
    ) -> TxnStep {
        match &mut self.state {
            ManagedState::Terminal { reason, .. } => {
                TxnStep::Immediate(terminal_recovery_outcome(reason))
            }
            ManagedState::Uninitialized => TxnStep::Immediate(Err(RealtimeError::NotConnected)),
            ManagedState::Live(live) => {
                if report.generation < live.generation.id {
                    return TxnStep::Immediate(Ok(RecoveryOutcome::Stale(
                        live.generation.session.clone(),
                    )));
                }
                if report.generation > live.generation.id {
                    return TxnStep::Immediate(Err(RealtimeError::provider(format!(
                        "invalid future generation report: reported {}, current is {}",
                        report.generation, live.generation.id
                    ))));
                }
                match &mut live.mode {
                    LiveMode::Recovering { txn } => {
                        TxnStep::Await { txn: Arc::clone(txn), effects: Vec::new() }
                    }
                    LiveMode::Serving { planned } => {
                        live.generation.fail();
                        let active_arc = Arc::clone(&live.generation);
                        let deadline = now + policy_window;
                        if let Some(planned_txn) = planned.take() {
                            planned_txn.update_phase(ReplacementPhase::Recovering {
                                cause: report.cause,
                                deadline,
                            });
                            let txn = Arc::clone(&planned_txn);
                            live.mode = LiveMode::Recovering { txn: planned_txn };
                            TxnStep::Await { txn, effects: Vec::new() }
                        } else {
                            let txn_id = self.next_txn_id;
                            self.next_txn_id += 1;
                            let phase =
                                ReplacementPhase::Recovering { cause: report.cause, deadline };
                            let txn =
                                Arc::new(ReplacementTxn::new(txn_id, active_arc.id + 1, phase));
                            live.mode = LiveMode::Recovering { txn: Arc::clone(&txn) };
                            TxnStep::Await {
                                txn: Arc::clone(&txn),
                                effects: vec![SupervisorEffect::SpawnReplacementWorker {
                                    originating_gen: active_arc,
                                    txn,
                                }],
                            }
                        }
                    }
                }
            }
        }
    }

    pub(super) fn step_attempt_result(
        &mut self,
        txn: &Arc<ReplacementTxn>,
        ctx: &AttemptContext<'_>,
        result: &Result<RecoveredSession>,
    ) -> Step<AttemptDecision> {
        let publish_outcome = |outcome: Result<RecoveryOutcome>| {
            SupervisorEffect::PublishTxnOutcome { outcome_tx: txn.outcome_tx.clone(), outcome }
        };

        match &mut self.state {
            ManagedState::Terminal { .. } => Step::Ready(AttemptDecision {
                transition: AttemptTransition::Terminal,
                guard_directive: CandidateGuardDirective::None,
                effects: vec![publish_outcome(Err(RealtimeError::SessionClosed))],
            }),
            ManagedState::Uninitialized => Step::Ready(AttemptDecision {
                transition: AttemptTransition::Terminal,
                guard_directive: CandidateGuardDirective::None,
                effects: vec![publish_outcome(Err(RealtimeError::NotConnected))],
            }),
            ManagedState::Live(live) => match &mut live.mode {
                LiveMode::Serving { planned } => {
                    if live.generation.id != ctx.originating_gen_id {
                        return Step::Ready(AttemptDecision {
                            transition: AttemptTransition::Terminal,
                            guard_directive: CandidateGuardDirective::None,
                            effects: vec![publish_outcome(Err(RealtimeError::config(
                                "originating generation changed during replacement",
                            )))],
                        });
                    }
                    let Some(p) = planned.as_ref().filter(|p| p.id == txn.id) else {
                        return Step::Ready(AttemptDecision {
                            transition: AttemptTransition::Terminal,
                            guard_directive: CandidateGuardDirective::None,
                            effects: vec![publish_outcome(Err(RealtimeError::config(
                                "planned transaction missing or superseded",
                            )))],
                        });
                    };
                    let _ = p;

                    match result {
                        Ok(recovered) => {
                            if live.generation.is_graceful_end_pending() {
                                return Step::WaitGracefulEnd(Arc::clone(&live.generation));
                            }
                            if live.generation.is_graceful_end()
                                || live.generation.session.is_gracefully_ended()
                            {
                                *planned = None;
                                return Step::Ready(AttemptDecision {
                                    transition: AttemptTransition::KeepServing,
                                    guard_directive: CandidateGuardDirective::MarkDetachFirst,
                                    effects: vec![
                                        SupervisorEffect::RetireCandidate(
                                            recovered.session.clone(),
                                        ),
                                        publish_outcome(Err(RealtimeError::SessionClosed)),
                                    ],
                                });
                            }
                            if let Some(expected_rev) = ctx.expected_revision
                                && self.config.revision != expected_rev
                            {
                                tracing::warn!(
                                    expected = expected_rev,
                                    current = self.config.revision,
                                    "candidate publication rejected: stale config revision"
                                );
                                *planned = None;
                                return Step::Ready(AttemptDecision {
                                    transition: AttemptTransition::KeepServing,
                                    guard_directive: CandidateGuardDirective::MarkDetachFirst,
                                    effects: vec![
                                        SupervisorEffect::RetireCandidate(
                                            recovered.session.clone(),
                                        ),
                                        publish_outcome(Err(RealtimeError::config(
                                            "candidate publication rejected: stale config revision",
                                        ))),
                                    ],
                                });
                            }

                            // Clear matching `planned` before `publish_serving` so we don't cancel
                            // our own winning worker token.
                            *planned = None;
                            let session = recovered.session.clone();
                            let continuity = recovered.continuity;
                            let (_, mut effects) =
                                self.publish_serving(session.clone(), None, Some(continuity));
                            effects.push(publish_outcome(Ok(RecoveryOutcome::Recovered {
                                session,
                                continuity,
                            })));
                            Step::Ready(AttemptDecision {
                                transition: AttemptTransition::Published,
                                guard_directive: CandidateGuardDirective::Disarm,
                                effects,
                            })
                        }
                        Err(err) => {
                            *planned = None;
                            Step::Ready(AttemptDecision {
                                transition: AttemptTransition::KeepServing,
                                guard_directive: CandidateGuardDirective::None,
                                effects: vec![publish_outcome(Err(err.clone()))],
                            })
                        }
                    }
                }
                LiveMode::Recovering { txn: cur_txn } => {
                    if cur_txn.id != txn.id {
                        return Step::Ready(AttemptDecision {
                            transition: AttemptTransition::Terminal,
                            guard_directive: CandidateGuardDirective::None,
                            effects: vec![publish_outcome(Err(RealtimeError::config(
                                "recovery transaction superseded",
                            )))],
                        });
                    }
                    match result {
                        Ok(recovered) => {
                            if let Some(expected_rev) = ctx.expected_revision
                                && self.config.revision != expected_rev
                            {
                                tracing::warn!(
                                    expected = expected_rev,
                                    current = self.config.revision,
                                    attempt = ctx.attempt_idx,
                                    max_attempts = ctx.max_attempts,
                                    "candidate publication rejected: stale config revision"
                                );
                                if ctx.is_exhausted() {
                                    let last_gen = Arc::clone(&live.generation);
                                    self.terminate_exhausted(Some(last_gen), None);
                                    return Step::Ready(AttemptDecision {
                                        transition: AttemptTransition::Terminal,
                                        guard_directive: CandidateGuardDirective::None,
                                        effects: vec![publish_outcome(Err(RealtimeError::config(
                                            "recovery exhausted: stale config revision on final attempt",
                                        )))],
                                    });
                                }
                                return Step::Ready(AttemptDecision {
                                    transition: AttemptTransition::RetryRecovering,
                                    guard_directive: CandidateGuardDirective::MarkDetachFirst,
                                    effects: vec![SupervisorEffect::RetireCandidate(
                                        recovered.session.clone(),
                                    )],
                                });
                            }

                            // Move out of `Recovering` without cancelling our own winning `cur_txn`.
                            let old_failed = live.generation.session.clone();
                            let continuity = recovered.continuity;
                            let session = recovered.session.clone();
                            let new_gen = self.install_serving(session.clone(), Some(continuity));
                            let next_gen = new_gen.id;
                            Step::Ready(AttemptDecision {
                                transition: AttemptTransition::Published,
                                guard_directive: CandidateGuardDirective::Disarm,
                                effects: vec![
                                    SupervisorEffect::BroadcastGeneration(next_gen),
                                    SupervisorEffect::CloseSessionBackground(old_failed),
                                    publish_outcome(Ok(RecoveryOutcome::Recovered {
                                        session,
                                        continuity,
                                    })),
                                ],
                            })
                        }
                        Err(err) => {
                            let snapshot = txn.snapshot_phase();
                            let current_cause = snapshot.cause();
                            let (cause_disposition, error_disposition) = match ctx.recovery_impl {
                                Some(impl_) => (
                                    impl_.classify(current_cause),
                                    impl_.classify_attempt_error(err),
                                ),
                                None => (RecoveryDisposition::Fatal, RecoveryDisposition::Fatal),
                            };

                            if cause_disposition == RecoveryDisposition::Fatal
                                || error_disposition == RecoveryDisposition::Fatal
                                || ctx.is_exhausted()
                            {
                                let terminal_err = if cause_disposition
                                    == RecoveryDisposition::Fatal
                                    && cause_is_interaction_expired(current_cause)
                                {
                                    RealtimeError::InteractionExpired
                                } else {
                                    err.clone()
                                };
                                tracing::warn!(
                                    cause_disposition = ?cause_disposition,
                                    error_disposition = ?error_disposition,
                                    exhausted = ctx.is_exhausted(),
                                    error_category = error_category(&terminal_err),
                                    server_code = error_server_code(&terminal_err),
                                    "managed recovery going terminal"
                                );
                                let last_gen = Arc::clone(&live.generation);
                                self.terminate_exhausted(
                                    Some(last_gen),
                                    Some(terminal_err.clone()),
                                );
                                Step::Ready(AttemptDecision {
                                    transition: AttemptTransition::Terminal,
                                    guard_directive: CandidateGuardDirective::None,
                                    effects: vec![publish_outcome(Err(terminal_err))],
                                })
                            } else {
                                Step::Ready(AttemptDecision {
                                    transition: AttemptTransition::RetryRecovering,
                                    guard_directive: CandidateGuardDirective::None,
                                    effects: Vec::new(),
                                })
                            }
                        }
                    }
                }
            },
        }
    }

    pub(super) fn defensive_terminalize_worker(
        &mut self,
        originating_gen_id: u64,
        txn: &Arc<ReplacementTxn>,
    ) -> Vec<SupervisorEffect> {
        if let ManagedState::Live(LiveEpoch {
            generation,
            mode: LiveMode::Recovering { txn: cur_txn },
            ..
        }) = &self.state
            && cur_txn.id == txn.id
        {
            tracing::warn!(
                generation = originating_gen_id,
                txn_id = txn.id,
                "worker exiting loop with authoritative Recovering; defensive terminalization"
            );
            let last_gen = Arc::clone(generation);
            self.terminate_exhausted(Some(last_gen), None);
            return vec![SupervisorEffect::PublishTxnOutcome {
                outcome_tx: txn.outcome_tx.clone(),
                outcome: Err(RealtimeError::provider(
                    "recovery exhausted: worker loop completed without terminalization",
                )),
            }];
        }
        Vec::new()
    }

    pub fn terminate_exhausted(
        &mut self,
        last_gen: Option<Arc<SessionGeneration>>,
        terminal_error: Option<RealtimeError>,
    ) {
        self.state = ManagedState::Terminal {
            reason: TerminalReason::Exhausted { terminal_error },
            _last_generation: last_gen,
        };
    }

    pub(super) fn close_all(&mut self) -> Vec<SupervisorEffect> {
        let mut effects = Vec::with_capacity(3);
        let prev = std::mem::replace(
            &mut self.state,
            ManagedState::Terminal {
                reason: TerminalReason::ExplicitClose,
                _last_generation: None,
            },
        );
        let old_session = match prev {
            ManagedState::Live(live) => {
                live.generation.fail();
                if let Some(token) = live.mode.cancel_token() {
                    effects.push(SupervisorEffect::CancelPlanned(token));
                }
                Some(live.generation.session.clone())
            }
            ManagedState::Uninitialized | ManagedState::Terminal { .. } => None,
        };
        effects.push(SupervisorEffect::BroadcastGeneration(u64::MAX));
        if let Some(session) = old_session {
            effects.push(SupervisorEffect::CloseSessionBlocking(session));
        }
        effects
    }

    pub(super) fn cancel_planned_for_generation(&mut self, gen_id: u64) -> Vec<SupervisorEffect> {
        if let ManagedState::Live(LiveEpoch {
            generation, mode: LiveMode::Serving { planned }, ..
        }) = &mut self.state
            && generation.id == gen_id
            && let Some(p) = planned.take()
        {
            return vec![SupervisorEffect::CancelPlanned(p.cancel_token.clone())];
        }
        Vec::new()
    }

    pub(super) fn finalize_graceful_end(&mut self, gen_id: u64) -> (bool, Vec<SupervisorEffect>) {
        if let ManagedState::Live(LiveEpoch {
            generation, mode: LiveMode::Serving { planned }, ..
        }) = &mut self.state
            && generation.id == gen_id
            && (generation.is_graceful_end() || generation.session.is_gracefully_ended())
        {
            generation.commit_graceful_end();
            let mut effects = Vec::new();
            if let Some(p) = planned.take() {
                effects.push(SupervisorEffect::CancelPlanned(p.cancel_token.clone()));
            }
            self.state = ManagedState::Terminal {
                reason: TerminalReason::ExplicitClose,
                _last_generation: None,
            };
            return (true, effects);
        }
        (false, Vec::new())
    }
}
