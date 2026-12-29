//! Pure Sans-IO protocol core and Mealy lifecycle state machine for Gemini Live Interactions.
//!
//! Owns **all** synchronous session state — Mealy [`SessionLifecycle`], transport
//! liveness, buffered [`ServerEvent`] queue, disconnect metadata, stream/turn
//! quiescence flags, barge-in fencing, and fail-closed `HashMap` RPC tool-call
//! correlation — with zero `tokio`, socket, timer, or `unsafe` dependencies.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use serde_json::json;

use crate::error::{RealtimeError, Result};
use crate::events::{InteractionStatus, ServerEvent, Usage};
use crate::recovery::RecoveryCause;
use crate::recovery::RecoveryDisposition;
use crate::session::DisconnectReason;

use super::wire::{ControlFrame, ServerFrame, ServerTerminalKind};

/// Hard ceiling on concurrent unanswered in-flight tool calls per interaction.
///
/// Steady-state voice turns carry `0..=4` pending tool calls; hitting `1,000`
/// indicates a runaway protocol stream and fails closed with
/// [`RealtimeError::Protocol`] rather than silently evicting a live call.
pub(super) const MAX_PENDING_CALLS: usize = 1000;

/// Bounded FIFO tombstone window for tool calls cancelled by `"output.interrupted"`
/// so late local tool completions drop cleanly (`Ok(())`) without sending
/// `"name": ""` on the wire or triggering fatal `WriteFailed` exhaustion.
pub(super) const MAX_ABANDONED_CALLS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PendingEnd {
    Complete,
    Detach,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EndingPhase {
    /// Won `Active -> Ending`, not yet in writer queue (cancel rolls back to `Active`).
    Claimed(PendingEnd),
    /// Enqueued to writer, awaiting sink flush ack (cancel aborts transport).
    Flushing(PendingEnd),
    /// `interaction.complete`/`cancel` flushed; draining trailing frames for final `Usage`.
    DrainingComplete,
}

#[derive(Debug, Clone)]
pub(super) enum EndOutcome {
    /// Clean completion (`interaction.completed` / `complete_silently` flushed + drained).
    Completed,
    /// Clean warm detach (`suspend_detached` flushed `interaction.disconnect`).
    Detached,
    /// Server-initiated clean cancellation (`interaction.cancelled` while `Active`).
    ServerCancelled,
    /// Server reported interaction expiry (always fatal; surfaces `InteractionExpired`).
    Expired,
    /// Aborted by `close()`, post-enqueue cancellation, or wire/transport error.
    Aborted(Option<RealtimeError>),
}

#[derive(Debug, Clone)]
pub(super) enum SessionLifecycle {
    Active,
    Ending(EndingPhase),
    /// Break-before-make single-client recovery handoff: writes rejected,
    /// `close()` skips `interaction.cancel`, recovery retries stay eligible.
    Handoff,
    /// Monotonic absorbing terminal state — once entered, never transitions out.
    Ended(EndOutcome),
}

#[derive(Debug, Clone)]
pub(super) enum LifecycleEvent {
    BeginEnd(PendingEnd),
    WriterEnqueued,
    WriterFlushed,
    WriterFailed,
    GuardDropped,
    BeginHandoff,
    CloseRequested,
    ServerCompleted,
    ServerCancelled,
    ServerExpired,
    DrainError(RealtimeError),
    DrainTimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LifecycleEffect {
    None,
    /// Caller won the `Active -> Ending` transition and owns sending the wire frame.
    Proceed,
    /// Idempotent hit on an already-committed matching end (`Completed` / `Detached`).
    AlreadyDone,
    /// Transition refused (another lifecycle op already owns the session).
    Rejected,
    /// `close()` / `detach_for_handoff()` should send a best-effort control frame.
    SendBestEffort(ControlFrame),
    /// Post-enqueue cancel or aborted pending op: mark transport closed & wake readers.
    AbortTransport,
}

/// Pure total Mealy transition function governing [`super::GeminiInteractionsSession`] lifecycle.
pub(super) fn step(
    state: SessionLifecycle,
    event: LifecycleEvent,
) -> (SessionLifecycle, LifecycleEffect) {
    use EndOutcome::*;
    use EndingPhase::*;
    use LifecycleEffect::*;
    use LifecycleEvent::*;
    use PendingEnd::*;
    use SessionLifecycle::*;

    match state {
        Active => match event {
            BeginEnd(kind) => (Ending(Claimed(kind)), Proceed),
            BeginHandoff => (Handoff, SendBestEffort(ControlFrame::Disconnect)),
            CloseRequested => (Ended(Aborted(Option::None)), SendBestEffort(ControlFrame::Cancel)),
            ServerCompleted => (Ended(Completed), None),
            LifecycleEvent::ServerCancelled => (Ended(EndOutcome::ServerCancelled), None),
            ServerExpired => (Ended(Expired), None),
            WriterEnqueued | WriterFlushed | WriterFailed | GuardDropped | DrainError(_)
            | DrainTimedOut => (Active, None),
        },

        Ending(ending) => match (ending, event) {
            (_, BeginEnd(_)) => (Ending(ending), Rejected),
            (_, BeginHandoff) => (Ending(ending), None),
            (_, CloseRequested) => {
                (Ended(Aborted(Some(RealtimeError::SessionClosed))), AbortTransport)
            }
            (_, ServerExpired) => (Ended(Expired), AbortTransport),
            (_, WriterFailed) => (Ended(Aborted(Option::None)), AbortTransport),
            (_, DrainError(err)) => (Ended(Aborted(Some(err))), AbortTransport),

            (Claimed(kind), WriterEnqueued) => (Ending(Flushing(kind)), None),
            (Claimed(_), GuardDropped) => (Active, None),

            // Detach finishes the instant the writer flushes `interaction.disconnect`;
            // Complete advances into bounded usage drain.
            (Flushing(Detach), WriterFlushed) => (Ended(Detached), None),
            (Flushing(Complete), WriterFlushed) => (Ending(DrainingComplete), None),
            (Flushing(_) | DrainingComplete, GuardDropped) => {
                (Ended(Aborted(Option::None)), AbortTransport)
            }

            (Claimed(Complete) | Flushing(Complete) | DrainingComplete, ServerCompleted)
            | (
                Claimed(Complete) | Flushing(Complete) | DrainingComplete,
                LifecycleEvent::ServerCancelled,
            ) => (Ended(Completed), None),
            (Claimed(Detach) | Flushing(Detach), ServerCompleted) => (Ended(Completed), None),
            (Claimed(Detach) | Flushing(Detach), LifecycleEvent::ServerCancelled) => {
                (Ended(Aborted(Option::None)), None)
            }

            (DrainingComplete, DrainTimedOut) => (Ended(Completed), None),
            (Claimed(_) | Flushing(_), DrainTimedOut)
            | (Flushing(_) | DrainingComplete, WriterEnqueued)
            | (Claimed(_) | DrainingComplete, WriterFlushed) => (Ending(ending), None),
        },

        Handoff => match event {
            BeginEnd(_) => (Handoff, Rejected),
            ServerExpired => (Ended(Expired), None),
            WriterEnqueued
            | WriterFlushed
            | WriterFailed
            | GuardDropped
            | BeginHandoff
            | CloseRequested
            | ServerCompleted
            | LifecycleEvent::ServerCancelled
            | DrainError(_)
            | DrainTimedOut => (Handoff, None),
        },

        Ended(outcome) => {
            let effect = match (&outcome, event) {
                (Completed, BeginEnd(Complete)) | (Detached, BeginEnd(Detach)) => AlreadyDone,
                (_, BeginEnd(_)) => Rejected,
                (
                    _,
                    WriterEnqueued
                    | WriterFlushed
                    | WriterFailed
                    | GuardDropped
                    | BeginHandoff
                    | CloseRequested
                    | ServerCompleted
                    | LifecycleEvent::ServerCancelled
                    | ServerExpired
                    | DrainError(_)
                    | DrainTimedOut,
                ) => None,
            };
            (Ended(outcome), effect)
        }
    }
}

#[derive(Debug)]
pub(super) enum PollLifecycle {
    Event(ServerEvent),
    Error(RealtimeError),
    Closed,
    ReadTransport,
}

/// Typed transition verdict for [`ProtocolCore::begin_tool_response`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ToolResponsePlan {
    /// Active tool call transitioned `Pending -> Sending`: serialize and send
    /// `function_result` with `name`, then commit via
    /// [`ProtocolCore::commit_tool_response_sent`] (or roll back via
    /// [`ProtocolCore::rollback_tool_response_send`] on error/cancellation).
    Send { name: String },
    /// Tool call is already `Sending` (concurrent duplicate), settled, or cancelled
    /// by `"output.interrupted"`; drop silently (`Ok(())`) without sending a
    /// duplicate or `"name": ""` on the wire.
    DropStale,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KeepaliveEligibility {
    /// Transport is open and session is `Active`; emit a silence keepalive frame now.
    Emit,
    /// Transport is open and teardown is only `Claimed` (rollback still possible); defer and re-arm.
    Defer,
    /// Transport is closed or lifecycle has irreversibly left `Active`; disarm keepalive permanently.
    Disarm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallPhase {
    Pending,
    Sending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallOrigin {
    CurrentSocket,
    RestoredFromPriorSocket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TombstoneKind {
    Interrupted,
    SettledThisSocket,
    SettledPriorSocket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InboundCall {
    Emit,
    Suppress,
}

#[derive(Debug, Clone)]
enum CorrelationSlot {
    Active { name: String, phase: CallPhase, origin: CallOrigin, seq: u64 },
    Terminal { kind: TombstoneKind, seq: u64 },
}

impl CorrelationSlot {
    fn seq(&self) -> u64 {
        match self {
            Self::Active { seq, .. } | Self::Terminal { seq, .. } => *seq,
        }
    }
}

#[derive(Debug, Clone)]
enum SnapshotSlot {
    Active { name: String },
    Terminal { kind: TombstoneKind },
}

/// Self-contained single-map tool-call correlation state machine quotienting
/// active RPC entries and terminal tombstones into one partial map
/// `Box<str> -> CorrelationSlot` (making active/tombstone overlap unrepresentable).
#[derive(Debug)]
struct ToolCorrelation {
    slots: HashMap<Box<str>, CorrelationSlot>,
    next_seq: u64,
    max_active: usize,
    max_terminal: usize,
}

impl ToolCorrelation {
    fn with_limits(max_active: usize, max_terminal: usize) -> Self {
        Self {
            slots: HashMap::new(),
            next_seq: 0,
            max_active: max_active.max(1),
            max_terminal: max_terminal.max(1),
        }
    }

    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    fn active_count(&self) -> usize {
        self.slots.values().filter(|slot| matches!(slot, CorrelationSlot::Active { .. })).count()
    }

    fn terminal_count(&self) -> usize {
        self.slots.values().filter(|slot| matches!(slot, CorrelationSlot::Terminal { .. })).count()
    }

    fn is_empty(&self) -> bool {
        self.active_count() == 0
    }

    fn trim_terminals(&mut self) {
        while self.terminal_count() > self.max_terminal {
            let victim = self
                .slots
                .iter()
                .filter_map(|(key, slot)| match slot {
                    CorrelationSlot::Terminal { seq, .. } => Some((key, *seq)),
                    CorrelationSlot::Active { .. } => None,
                })
                .min_by_key(|(_, seq)| *seq)
                .map(|(key, _)| key.clone());
            match victim {
                Some(key) => {
                    self.slots.remove(&key);
                }
                None => break,
            }
        }
    }

    fn on_function_call(&mut self, call_id: &str, name: &str) -> Result<InboundCall> {
        match self.slots.get_mut(call_id) {
            Some(CorrelationSlot::Active { origin, .. }) => {
                return Ok(match *origin {
                    CallOrigin::CurrentSocket => InboundCall::Suppress,
                    CallOrigin::RestoredFromPriorSocket => {
                        *origin = CallOrigin::CurrentSocket;
                        InboundCall::Emit
                    }
                });
            }
            Some(CorrelationSlot::Terminal {
                kind: TombstoneKind::Interrupted | TombstoneKind::SettledThisSocket,
                ..
            }) => {
                return Ok(InboundCall::Suppress);
            }
            Some(CorrelationSlot::Terminal { kind: TombstoneKind::SettledPriorSocket, .. })
            | None => {}
        }
        if self.active_count() >= self.max_active {
            return Err(RealtimeError::protocol(format!(
                "pending tool calls exceeded ceiling ({})",
                self.max_active
            )));
        }
        let seq = self.alloc_seq();
        self.slots.insert(
            call_id.into(),
            CorrelationSlot::Active {
                name: name.to_string(),
                phase: CallPhase::Pending,
                origin: CallOrigin::CurrentSocket,
                seq,
            },
        );
        Ok(InboundCall::Emit)
    }

    fn begin_send(&mut self, call_id: &str) -> Result<ToolResponsePlan> {
        match self.slots.get_mut(call_id) {
            Some(CorrelationSlot::Active { name, phase, .. }) => match *phase {
                CallPhase::Pending => {
                    *phase = CallPhase::Sending;
                    Ok(ToolResponsePlan::Send { name: name.clone() })
                }
                CallPhase::Sending => Ok(ToolResponsePlan::DropStale),
            },
            Some(CorrelationSlot::Terminal { .. }) => Ok(ToolResponsePlan::DropStale),
            None => Err(RealtimeError::protocol(format!(
                "missing tool name for call_id '{call_id}' in Live Interactions function_result"
            ))),
        }
    }

    fn rollback_send(&mut self, call_id: &str) {
        if let Some(CorrelationSlot::Active { phase, .. }) = self.slots.get_mut(call_id)
            && *phase == CallPhase::Sending
        {
            *phase = CallPhase::Pending;
        }
    }

    fn commit_sent(&mut self, call_id: &str) -> bool {
        if matches!(self.slots.get(call_id), Some(CorrelationSlot::Active { .. })) {
            let seq = self.alloc_seq();
            self.slots.insert(
                call_id.into(),
                CorrelationSlot::Terminal { kind: TombstoneKind::SettledThisSocket, seq },
            );
            self.trim_terminals();
            true
        } else {
            false
        }
    }

    fn interrupt_all(&mut self) {
        let mut interrupted = false;
        for slot in self.slots.values_mut() {
            if let CorrelationSlot::Active { seq, .. } = slot {
                *slot = CorrelationSlot::Terminal { kind: TombstoneKind::Interrupted, seq: *seq };
                interrupted = true;
            }
        }
        if interrupted {
            self.trim_terminals();
        }
    }

    fn snapshot(&self) -> ToolCorrelationSnapshot {
        let mut ordered: Vec<_> = self.slots.iter().collect();
        ordered.sort_by_key(|(_, slot)| slot.seq());
        let entries = ordered
            .into_iter()
            .map(|(call_id, slot)| {
                let snap_slot = match slot {
                    CorrelationSlot::Active { name, .. } => {
                        SnapshotSlot::Active { name: name.clone() }
                    }
                    CorrelationSlot::Terminal { kind, .. } => {
                        SnapshotSlot::Terminal { kind: *kind }
                    }
                };
                (call_id.clone(), snap_slot)
            })
            .collect();
        ToolCorrelationSnapshot { entries }
    }

    fn restore(&mut self, snapshot: ToolCorrelationSnapshot) {
        for (call_id, slot) in snapshot.entries {
            match slot {
                SnapshotSlot::Active { name } => {
                    if !matches!(self.slots.get(&call_id), Some(CorrelationSlot::Active { .. }))
                        && self.active_count() < self.max_active
                    {
                        let seq = self.alloc_seq();
                        self.slots.insert(
                            call_id,
                            CorrelationSlot::Active {
                                name,
                                phase: CallPhase::Pending,
                                origin: CallOrigin::RestoredFromPriorSocket,
                                seq,
                            },
                        );
                    }
                }
                SnapshotSlot::Terminal { kind } => {
                    if !matches!(self.slots.get(&call_id), Some(CorrelationSlot::Active { .. })) {
                        let restored_kind = match kind {
                            TombstoneKind::SettledThisSocket
                            | TombstoneKind::SettledPriorSocket => {
                                TombstoneKind::SettledPriorSocket
                            }
                            TombstoneKind::Interrupted => TombstoneKind::Interrupted,
                        };
                        let seq = self.alloc_seq();
                        self.slots.insert(
                            call_id,
                            CorrelationSlot::Terminal { kind: restored_kind, seq },
                        );
                    }
                }
            }
        }
        self.trim_terminals();
    }
}

/// Snapshot of active and terminal tool-call correlation state carried across
/// warm same-`interaction_id` [`super::GeminiInteractionsSession::recover`] handoffs.
#[derive(Debug, Clone)]
pub(super) struct ToolCorrelationSnapshot {
    entries: Vec<(Box<str>, SnapshotSlot)>,
}

/// Progress of model output within the current turn (quotienting
/// `response_open` and `emitted_output_in_turn` so `(open=true, emitted=false)`
/// is unrepresentable).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputProgress {
    None,
    OutputEmitted,
    ResponseOpened,
}

impl OutputProgress {
    fn emit(self) -> Self {
        match self {
            Self::ResponseOpened => Self::ResponseOpened,
            Self::None | Self::OutputEmitted => Self::OutputEmitted,
        }
    }

    fn is_nonempty(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Quotiented turn state replacing 4 coupled fields (`response_open`,
/// `emitted_output_in_turn`, `model_turn_active`, `active_audio_stream_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum TurnPhase {
    Idle { progress: OutputProgress },
    ModelActive { audio_stream_id: Option<String>, progress: OutputProgress },
}

impl Default for TurnPhase {
    fn default() -> Self {
        Self::Idle { progress: OutputProgress::None }
    }
}

impl TurnPhase {
    fn is_idle(&self) -> bool {
        matches!(self, Self::Idle { .. })
    }

    fn progress(&self) -> OutputProgress {
        match self {
            Self::Idle { progress } | Self::ModelActive { progress, .. } => *progress,
        }
    }

    fn audio_stream_id(&self) -> Option<&str> {
        match self {
            Self::Idle { .. } => None,
            Self::ModelActive { audio_stream_id, .. } => audio_stream_id.as_deref(),
        }
    }

    fn mark_model_active(&mut self) {
        if let Self::Idle { progress } = *self {
            *self = Self::ModelActive { audio_stream_id: None, progress };
        }
    }

    fn clear_model_active(&mut self) {
        *self = Self::Idle { progress: self.progress() };
    }

    fn on_audio_start(&mut self, stream_id: String) -> bool {
        let opened = !matches!(self.progress(), OutputProgress::ResponseOpened);
        *self = Self::ModelActive {
            audio_stream_id: Some(stream_id),
            progress: OutputProgress::ResponseOpened,
        };
        opened
    }

    fn on_audio_append(&mut self, stream_id: Option<String>) -> (String, bool) {
        let opened = !matches!(self.progress(), OutputProgress::ResponseOpened);
        let cur_stream = match std::mem::take(self) {
            Self::Idle { .. } => None,
            Self::ModelActive { audio_stream_id, .. } => audio_stream_id,
        };
        let item_id = stream_id.or_else(|| cur_stream.clone()).unwrap_or_default();
        *self = Self::ModelActive {
            audio_stream_id: cur_stream,
            progress: OutputProgress::ResponseOpened,
        };
        (item_id, opened)
    }

    fn on_audio_stop(&mut self, stream_id: Option<String>, has_pending_tools: bool) -> String {
        let (was_active, mut cur_stream, progress) = match std::mem::take(self) {
            Self::Idle { progress } => (false, None, progress),
            Self::ModelActive { audio_stream_id, progress } => (true, audio_stream_id, progress),
        };
        let item_id = match stream_id {
            Some(explicit) => {
                if cur_stream.as_deref() == Some(explicit.as_str()) {
                    cur_stream = None;
                }
                explicit
            }
            None => cur_stream.take().unwrap_or_default(),
        };
        *self = if (was_active && !has_pending_tools) || cur_stream.is_some() {
            Self::ModelActive { audio_stream_id: cur_stream, progress }
        } else {
            Self::Idle { progress }
        };
        item_id
    }

    fn on_model_transcript(&mut self) {
        let progress = self.progress().emit();
        let cur_stream = match std::mem::take(self) {
            Self::Idle { .. } => None,
            Self::ModelActive { audio_stream_id, .. } => audio_stream_id,
        };
        *self = Self::ModelActive { audio_stream_id: cur_stream, progress };
    }

    fn on_function_call(&mut self) {
        let progress = self.progress().emit();
        if self.audio_stream_id().is_none() {
            *self = Self::Idle { progress };
        } else if let Self::ModelActive { progress: p, .. } = self {
            *p = progress;
        }
    }

    fn on_requires_action(&mut self) {
        if self.audio_stream_id().is_none() {
            *self = Self::Idle { progress: self.progress() };
        }
    }

    fn on_interrupted(&mut self) {
        *self = Self::default();
    }

    fn finish_idle(&mut self) -> bool {
        let close_turn = self.progress().is_nonempty();
        *self = Self::default();
        close_turn
    }
}

#[derive(Debug)]
enum DrainAction {
    Ignore,
    BufferUsage(ServerEvent),
    Terminal { lifecycle_event: LifecycleEvent, usage_event: Option<ServerEvent> },
}

fn classify_drain_frame(frame: ServerFrame) -> Result<DrainAction> {
    match frame {
        ServerFrame::Error(wire_err) => Err(wire_err.into_realtime_error()),
        ServerFrame::Terminal { kind, usage } => {
            let lifecycle_event = match kind {
                ServerTerminalKind::Completed => LifecycleEvent::ServerCompleted,
                ServerTerminalKind::Cancelled => LifecycleEvent::ServerCancelled,
            };
            Ok(DrainAction::Terminal { lifecycle_event, usage_event: usage.map(make_usage_event) })
        }
        ServerFrame::StatusUpdate { usage: Some(usage), .. }
        | ServerFrame::UsageUpdate { usage: Some(usage) } => {
            Ok(DrainAction::BufferUsage(make_usage_event(usage)))
        }
        ServerFrame::Connected(_)
        | ServerFrame::AudioStart { .. }
        | ServerFrame::AudioAppend { .. }
        | ServerFrame::AudioStop { .. }
        | ServerFrame::OutputInterrupted
        | ServerFrame::TranscriptStart { .. }
        | ServerFrame::TranscriptDelta { .. }
        | ServerFrame::TranscriptStop { .. }
        | ServerFrame::FunctionCall { .. }
        | ServerFrame::StatusUpdate { usage: None, .. }
        | ServerFrame::UsageUpdate { usage: None }
        | ServerFrame::RequiresReconnection { .. }
        | ServerFrame::Ignored => Ok(DrainAction::Ignore),
    }
}

fn new_event_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn make_usage_event(usage: Usage) -> ServerEvent {
    ServerEvent::Usage { event_id: new_event_id(), usage }
}

#[derive(Debug, Clone)]
struct TranscriptBuffer {
    source: String,
    text: String,
}

#[derive(Debug, Default)]
struct FrameOutcome {
    events: Vec<ServerEvent>,
    lifecycle_event: Option<LifecycleEvent>,
    extra_effect: Option<IngestEffect>,
}

impl FrameOutcome {
    fn events(events: Vec<ServerEvent>) -> Self {
        Self { events, lifecycle_event: None, extra_effect: None }
    }
}

/// Pure Elm/Haskell-style command returned by [`ProtocolCore::ingest_frame`],
/// interpreted by one exhaustive `match` in the async transport shell.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum IngestOutcome {
    /// Strictly `DrainingComplete` (or post-`Completed`): trailing malformed JSON
    /// ignored with metadata byte count only; no other effects possible.
    IgnoredMalformedDrain { bytes: usize },
    /// Normal frame ingestion; zero or more independent transport effects.
    Applied(Vec<IngestEffect>),
}

/// Atomic side-effect command emitted inside [`IngestOutcome::Applied`].
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IngestEffect {
    NotifyWaiters,
    AbortTransport,
    SetPlannedRotation(Duration),
    ClearPlannedRotation,
}

/// Single-authority Sans-IO state machine for [`super::GeminiInteractionsSession`].
///
/// Unifies Mealy lifecycle state, event buffering, turn-quiescence/barge-in
/// flags, and fail-closed `HashMap` tool-call correlation behind one synchronous
/// lock so suppression checks, protocol mutations, and `event_queue` commits
/// execute in a single atomic step.
#[derive(Debug)]
pub(super) struct ProtocolCore {
    phase: SessionLifecycle,
    transport_open: bool,
    event_queue: VecDeque<ServerEvent>,
    last_disconnect: Option<DisconnectReason>,

    turn: TurnPhase,
    transcripts: HashMap<String, TranscriptBuffer>,
    tools: ToolCorrelation,
    speech_active: bool,
    activity_open: bool,
    connected_ack_seen: bool,
}

impl ProtocolCore {
    pub(super) fn new(connected_ack_seen: bool) -> Self {
        Self::with_limits(connected_ack_seen, MAX_PENDING_CALLS, MAX_ABANDONED_CALLS)
    }

    fn with_limits(
        connected_ack_seen: bool,
        max_pending_calls: usize,
        max_abandoned_calls: usize,
    ) -> Self {
        Self {
            phase: SessionLifecycle::Active,
            transport_open: true,
            event_queue: VecDeque::new(),
            last_disconnect: None,
            turn: TurnPhase::default(),
            transcripts: HashMap::new(),
            tools: ToolCorrelation::with_limits(max_pending_calls, max_abandoned_calls),
            speech_active: false,
            activity_open: false,
            connected_ack_seen,
        }
    }

    // --- Lifecycle transitions & predicates ---

    pub(super) fn apply_lifecycle(&mut self, event: LifecycleEvent) -> LifecycleEffect {
        let was_open = self.transport_open;
        let prev = std::mem::replace(&mut self.phase, SessionLifecycle::Active);
        let (next, mut effect) = step(prev, event);
        if matches!(next, SessionLifecycle::Handoff | SessionLifecycle::Ended(_)) {
            self.transport_open = false;
        }
        if matches!(effect, LifecycleEffect::SendBestEffort(_)) && !was_open {
            effect = LifecycleEffect::None;
        }
        self.phase = next;
        effect
    }

    pub(super) fn push_event(&mut self, event: ServerEvent) {
        self.event_queue.push_back(event);
    }

    pub(super) fn pop_event(&mut self) -> Option<ServerEvent> {
        self.event_queue.pop_front()
    }

    pub(super) fn mark_transport_closed(&mut self) {
        self.transport_open = false;
    }

    pub(super) fn record_server_close(&mut self, disconnect: DisconnectReason, expired: bool) {
        self.last_disconnect = Some(disconnect);
        if expired {
            let _ = self.apply_lifecycle(LifecycleEvent::ServerExpired);
        } else {
            self.transport_open = false;
        }
    }

    pub(super) fn disconnect_reason(&self) -> Option<DisconnectReason> {
        self.last_disconnect.clone()
    }

    pub(super) fn is_transport_open(&self) -> bool {
        self.transport_open
    }

    pub(super) fn is_connected(&self) -> bool {
        self.transport_open
            && !matches!(self.phase, SessionLifecycle::Handoff | SessionLifecycle::Ended(_))
    }

    pub(super) fn is_gracefully_ended(&self) -> bool {
        matches!(
            self.phase,
            SessionLifecycle::Ended(
                EndOutcome::Completed | EndOutcome::Detached | EndOutcome::ServerCancelled
            )
        )
    }

    pub(super) fn is_expired(&self) -> bool {
        matches!(self.phase, SessionLifecycle::Ended(EndOutcome::Expired))
    }

    /// Authoritative output-suppression predicate checked inside [`Self::ingest_frame`].
    pub(super) fn is_suppressing_output(&self) -> bool {
        matches!(
            self.phase,
            SessionLifecycle::Ending(
                EndingPhase::Claimed(PendingEnd::Complete)
                    | EndingPhase::Flushing(PendingEnd::Complete)
                    | EndingPhase::DrainingComplete
            ) | SessionLifecycle::Ended(EndOutcome::Completed)
        )
    }

    /// Monotonic hint safe to check *outside* the lock to skip base64 audio
    /// decoding once `complete_silently()` has enqueued its terminal frame
    /// (cannot roll back to `Active`).
    pub(super) fn is_monotonically_suppressing_output(&self) -> bool {
        matches!(
            self.phase,
            SessionLifecycle::Ending(
                EndingPhase::Flushing(PendingEnd::Complete) | EndingPhase::DrainingComplete
            ) | SessionLifecycle::Ended(_)
        )
    }

    /// Malformed trailing JSON is tolerated strictly once `DrainingComplete`
    /// has begun (or `Completed` has committed); active, `Claimed`, and
    /// `Flushing` phases fail loudly on invalid JSON.
    fn ignores_malformed_trailing_json(&self) -> bool {
        matches!(
            self.phase,
            SessionLifecycle::Ending(EndingPhase::DrainingComplete)
                | SessionLifecycle::Ended(EndOutcome::Completed)
        )
    }

    pub(super) fn is_drain_done(&self) -> bool {
        !self.transport_open || matches!(self.phase, SessionLifecycle::Ended(_))
    }

    pub(super) fn keepalive_eligibility(&self) -> KeepaliveEligibility {
        if !self.transport_open {
            return KeepaliveEligibility::Disarm;
        }
        match self.phase {
            SessionLifecycle::Active => KeepaliveEligibility::Emit,
            SessionLifecycle::Ending(EndingPhase::Claimed(_)) => KeepaliveEligibility::Defer,
            SessionLifecycle::Handoff
            | SessionLifecycle::Ended(_)
            | SessionLifecycle::Ending(EndingPhase::Flushing(_) | EndingPhase::DrainingComplete) => {
                KeepaliveEligibility::Disarm
            }
        }
    }

    pub(super) fn ensure_writable(&self) -> Result<()> {
        if !matches!(self.phase, SessionLifecycle::Active) {
            return Err(RealtimeError::SessionClosed);
        }
        if !self.transport_open {
            return Err(RealtimeError::NotConnected);
        }
        Ok(())
    }

    pub(super) fn poll_lifecycle(&mut self) -> PollLifecycle {
        if let Some(ev) = self.event_queue.pop_front() {
            return PollLifecycle::Event(ev);
        }
        match self.phase {
            SessionLifecycle::Ended(EndOutcome::Expired) => {
                self.transport_open = false;
                PollLifecycle::Error(RealtimeError::InteractionExpired)
            }
            SessionLifecycle::Ended(_) | SessionLifecycle::Handoff => {
                self.transport_open = false;
                PollLifecycle::Closed
            }
            SessionLifecycle::Active | SessionLifecycle::Ending(_) => {
                if self.transport_open {
                    PollLifecycle::ReadTransport
                } else {
                    PollLifecycle::Closed
                }
            }
        }
    }

    pub(super) fn complete_outcome(&self) -> Result<bool> {
        match &self.phase {
            SessionLifecycle::Ended(EndOutcome::Completed) => Ok(true),
            SessionLifecycle::Ended(EndOutcome::Expired) => Err(RealtimeError::InteractionExpired),
            SessionLifecycle::Ended(EndOutcome::Aborted(Some(err))) => Err(err.clone()),
            SessionLifecycle::Ended(EndOutcome::Aborted(None)) => Err(RealtimeError::SessionClosed),
            _ => Ok(false),
        }
    }

    pub(super) fn detach_outcome(&self) -> Result<bool> {
        match &self.phase {
            SessionLifecycle::Ended(EndOutcome::Detached) => Ok(true),
            SessionLifecycle::Ended(EndOutcome::Expired) => Err(RealtimeError::InteractionExpired),
            SessionLifecycle::Ended(EndOutcome::Aborted(Some(err))) => Err(err.clone()),
            SessionLifecycle::Ended(EndOutcome::Aborted(None)) => Err(RealtimeError::SessionClosed),
            _ => Ok(false),
        }
    }

    pub(super) fn classify_recovery(&self, cause: &RecoveryCause) -> RecoveryDisposition {
        if !matches!(self.phase, SessionLifecycle::Active | SessionLifecycle::Handoff) {
            return RecoveryDisposition::Fatal;
        }
        match cause {
            RecoveryCause::ReadFailed(err) | RecoveryCause::WriteFailed(err) => {
                if matches!(err.as_ref(), RealtimeError::InteractionExpired) {
                    RecoveryDisposition::Fatal
                } else if err.is_connection_reset() {
                    RecoveryDisposition::Recoverable
                } else {
                    RecoveryDisposition::Fatal
                }
            }
            RecoveryCause::UnexpectedEof
                if !self.connected_ack_seen && self.last_disconnect.is_some() =>
            {
                RecoveryDisposition::Fatal
            }
            RecoveryCause::UnexpectedEof | RecoveryCause::PlannedRotation { .. } => {
                RecoveryDisposition::Recoverable
            }
        }
    }

    // --- Turn quiescence & RPC tool-call correlation ---

    fn has_open_user_transcript(&self) -> bool {
        self.transcripts.values().any(|entry| entry.source == "user")
    }

    /// Whether the interaction is currently quiescent for a native `interaction.update`.
    pub(super) fn is_turn_idle(&self) -> bool {
        !self.speech_active
            && !self.activity_open
            && self.turn.is_idle()
            && !self.has_open_user_transcript()
    }

    /// Begin sending a `function_result` for `call_id`, transitioning
    /// `Pending -> Sending` so concurrent duplicate sends drop cleanly as
    /// [`ToolResponsePlan::DropStale`] instead of starting a second paid turn.
    ///
    /// On enqueue failure or future cancellation, callers MUST call
    /// [`Self::rollback_tool_response_send`] to restore `Sending -> Pending`.
    pub(super) fn begin_tool_response(&mut self, call_id: &str) -> Result<ToolResponsePlan> {
        self.tools.begin_send(call_id)
    }

    /// Roll back an uncommitted `Sending` transition back to `Pending` when
    /// writer enqueue fails or the `send_tool_response` future is cancelled.
    pub(super) fn rollback_tool_response_send(&mut self, call_id: &str) {
        self.tools.rollback_send(call_id);
    }

    /// Commit a successfully enqueued `function_result`, moving `call_id` to a
    /// settled tombstone so post-commit duplicates hit `DropStale`, and marking
    /// `model_turn_active = true` unless an intervening `"output.interrupted"`
    /// already abandoned the call.
    pub(super) fn commit_tool_response_sent(&mut self, call_id: &str) {
        if self.tools.commit_sent(call_id) {
            self.turn.mark_model_active();
        }
    }

    /// Snapshot active/tombstone tool-call state before warm `recover()` on the
    /// same `interaction_id`. Any in-flight `Sending` entries flatten to
    /// `(call_id, name)` so they reset to `Pending` on restore.
    pub(super) fn snapshot_tool_correlation(&self) -> ToolCorrelationSnapshot {
        self.tools.snapshot()
    }

    /// Restore active/tombstone tool-call state onto a warm-reattached candidate
    /// session targeting the same server-side `interaction_id`.
    pub(super) fn restore_tool_correlation(&mut self, snapshot: ToolCorrelationSnapshot) {
        self.tools.restore(snapshot);
    }

    pub(super) fn try_open_activity(&mut self) -> bool {
        !std::mem::replace(&mut self.activity_open, true)
    }

    pub(super) fn try_close_activity(&mut self) -> bool {
        std::mem::replace(&mut self.activity_open, false)
    }

    // --- Atomic frame ingestion ---

    /// Atomically checks output suppression, mutates protocol/lifecycle state,
    /// commits resulting [`ServerEvent`]s into `self.event_queue`, and returns
    /// an algebraic [`IngestOutcome`] command for the outer I/O shell.
    pub(super) fn ingest_frame(
        &mut self,
        parsed: Result<ServerFrame>,
        raw_bytes: usize,
    ) -> (Result<()>, IngestOutcome) {
        if self.is_suppressing_output() {
            let frame = match parsed {
                Ok(f) => f,
                Err(err) => {
                    if self.ignores_malformed_trailing_json() {
                        return (Ok(()), IngestOutcome::IgnoredMalformedDrain { bytes: raw_bytes });
                    }
                    return (Err(err), IngestOutcome::Applied(Vec::new()));
                }
            };
            match classify_drain_frame(frame) {
                Ok(DrainAction::Ignore) => (Ok(()), IngestOutcome::Applied(Vec::new())),
                Ok(DrainAction::BufferUsage(usage_ev)) => {
                    self.event_queue.push_back(usage_ev);
                    (Ok(()), IngestOutcome::Applied(Vec::new()))
                }
                Ok(DrainAction::Terminal { lifecycle_event, usage_event }) => {
                    self.event_queue.extend(usage_event);
                    let _ = self.apply_lifecycle(lifecycle_event);
                    (
                        Ok(()),
                        IngestOutcome::Applied(vec![
                            IngestEffect::ClearPlannedRotation,
                            IngestEffect::NotifyWaiters,
                        ]),
                    )
                }
                Err(err) => {
                    let ev = if matches!(err, RealtimeError::InteractionExpired) {
                        LifecycleEvent::ServerExpired
                    } else {
                        LifecycleEvent::DrainError(err.clone())
                    };
                    let mut effects = Vec::with_capacity(2);
                    if self.apply_lifecycle(ev) == LifecycleEffect::AbortTransport {
                        effects.push(IngestEffect::AbortTransport);
                    }
                    effects.push(IngestEffect::NotifyWaiters);
                    (Err(err), IngestOutcome::Applied(effects))
                }
            }
        } else {
            let frame = match parsed {
                Ok(f) => f,
                Err(err) => return (Err(err), IngestOutcome::Applied(Vec::new())),
            };
            match self.handle_active_frame(frame) {
                Ok(outcome) => {
                    if !outcome.events.is_empty() {
                        self.event_queue.extend(outcome.events);
                    }
                    // Normal streaming frames (`AudioAppend`, `TranscriptDelta`, etc.)
                    // carry neither `extra_effect` nor `lifecycle_event`, keeping
                    // `Vec::new()` zero-allocation on the 20 ms audio hot path.
                    let mut effects = Vec::new();
                    if let Some(extra) = outcome.extra_effect {
                        effects.push(extra);
                    }
                    if let Some(lifecycle_event) = outcome.lifecycle_event {
                        let _ = self.apply_lifecycle(lifecycle_event);
                        effects.push(IngestEffect::NotifyWaiters);
                    }
                    (Ok(()), IngestOutcome::Applied(effects))
                }
                Err(err) => {
                    let mut effects = Vec::new();
                    if matches!(err, RealtimeError::InteractionExpired) {
                        let _ = self.apply_lifecycle(LifecycleEvent::ServerExpired);
                        effects.push(IngestEffect::NotifyWaiters);
                    }
                    (Err(err), IngestOutcome::Applied(effects))
                }
            }
        }
    }

    fn handle_active_frame(&mut self, frame: ServerFrame) -> Result<FrameOutcome> {
        match frame {
            ServerFrame::Connected(session) => {
                self.connected_ack_seen = true;
                Ok(FrameOutcome::events(vec![ServerEvent::SessionCreated {
                    event_id: new_event_id(),
                    session,
                }]))
            }

            ServerFrame::AudioStart { stream_id } => {
                if !self.has_open_user_transcript() {
                    self.speech_active = false;
                }
                if self.turn.on_audio_start(stream_id.clone()) {
                    Ok(FrameOutcome::events(vec![ServerEvent::ResponseCreated {
                        event_id: new_event_id(),
                        response: json!({ "stream_id": stream_id }),
                    }]))
                } else {
                    Ok(FrameOutcome::default())
                }
            }

            ServerFrame::AudioAppend { stream_id, payload } => {
                let Some(delta) = payload.into_bytes()? else {
                    return Ok(FrameOutcome::default());
                };
                if !self.has_open_user_transcript() {
                    self.speech_active = false;
                }
                let (item_id, opened) = self.turn.on_audio_append(stream_id);
                let mut events = Vec::with_capacity(2);
                // On warm mid-response reconnects Live Interactions omits `output.audio.start`
                // and resumes directly with `output.audio.append`; synthesize ResponseCreated
                // so downstream metering and playback state machines open the turn cleanly.
                if opened {
                    events.push(ServerEvent::ResponseCreated {
                        event_id: new_event_id(),
                        response: json!({
                            "stream_id": item_id,
                            "synthesized": true
                        }),
                    });
                }
                events.push(ServerEvent::AudioDelta {
                    event_id: new_event_id(),
                    response_id: String::new(),
                    item_id,
                    output_index: 0,
                    content_index: 0,
                    delta,
                });
                Ok(FrameOutcome::events(events))
            }

            ServerFrame::AudioStop { stream_id } => {
                let item_id = self.turn.on_audio_stop(stream_id, !self.tools.is_empty());
                Ok(FrameOutcome::events(vec![ServerEvent::AudioDone {
                    event_id: new_event_id(),
                    response_id: String::new(),
                    item_id,
                    output_index: 0,
                    content_index: 0,
                }]))
            }

            ServerFrame::OutputInterrupted => {
                // Move any active tool calls into `Interrupted` tombstones so late
                // local completions hit `ToolResponsePlan::DropStale` (`Ok(())`, zero
                // wire frames) and atomically arm `speech_active = true` alongside
                // resetting `TurnPhase` so `is_turn_idle()` never leaks `true`.
                self.tools.interrupt_all();
                self.turn.on_interrupted();
                let speech_already_active = std::mem::replace(&mut self.speech_active, true);
                let mut events = Vec::with_capacity(2);
                if !speech_already_active {
                    events.push(ServerEvent::SpeechStarted {
                        event_id: new_event_id(),
                        audio_start_ms: 0,
                    });
                }
                events.push(ServerEvent::ResponseCancelled { event_id: new_event_id() });
                Ok(FrameOutcome::events(events))
            }

            ServerFrame::TranscriptStart { transcript_id, source } => {
                if let Some(tid) = transcript_id {
                    let source = source.unwrap_or_else(|| "model".to_string());
                    if source == "user" {
                        self.speech_active = true;
                    }
                    self.transcripts.insert(tid, TranscriptBuffer { source, text: String::new() });
                }
                Ok(FrameOutcome::default())
            }

            ServerFrame::TranscriptDelta { transcript_id, source, text, transcription_type } => {
                if transcription_type.as_deref() == Some("interim") {
                    return Ok(FrameOutcome::default());
                }
                let Some(text) = text.filter(|t| !t.is_empty()) else {
                    return Ok(FrameOutcome::default());
                };
                let tid = transcript_id.unwrap_or_default();
                let entry =
                    self.transcripts.entry(tid.clone()).or_insert_with(|| TranscriptBuffer {
                        source: source.unwrap_or_else(|| "model".to_string()),
                        text: String::new(),
                    });
                entry.text.push_str(&text);
                let src = entry.source.clone();
                if src != "user" {
                    self.turn.on_model_transcript();
                }
                if src == "user" {
                    Ok(FrameOutcome::events(vec![ServerEvent::InputTranscriptDelta {
                        item_id: tid,
                        content_index: 0,
                        delta: text,
                    }]))
                } else {
                    Ok(FrameOutcome::events(vec![ServerEvent::TranscriptDelta {
                        event_id: new_event_id(),
                        response_id: String::new(),
                        item_id: tid,
                        output_index: 0,
                        content_index: 0,
                        delta: text,
                    }]))
                }
            }

            ServerFrame::TranscriptStop { transcript_id } => {
                let tid = transcript_id.unwrap_or_default();
                let Some(entry) = self.transcripts.remove(&tid) else {
                    return Ok(FrameOutcome::default());
                };
                if entry.source == "user" {
                    if !self.has_open_user_transcript() {
                        self.speech_active = false;
                    }
                    if entry.text.is_empty() {
                        Ok(FrameOutcome::default())
                    } else {
                        Ok(FrameOutcome::events(vec![ServerEvent::InputTranscriptCompleted {
                            item_id: tid,
                            content_index: 0,
                            transcript: entry.text,
                        }]))
                    }
                } else if entry.text.is_empty() {
                    Ok(FrameOutcome::default())
                } else {
                    Ok(FrameOutcome::events(vec![ServerEvent::TranscriptDone {
                        event_id: new_event_id(),
                        response_id: String::new(),
                        item_id: tid,
                        output_index: 0,
                        content_index: 0,
                        transcript: entry.text,
                    }]))
                }
            }

            ServerFrame::FunctionCall { call_id, name, arguments } => {
                match self.tools.on_function_call(&call_id, &name)? {
                    InboundCall::Suppress => Ok(FrameOutcome::default()),
                    InboundCall::Emit => {
                        self.turn.on_function_call();
                        Ok(FrameOutcome::events(vec![ServerEvent::FunctionCallDone {
                            event_id: new_event_id(),
                            response_id: String::new(),
                            item_id: call_id.clone(),
                            output_index: 0,
                            call_id,
                            name,
                            arguments,
                        }]))
                    }
                }
            }

            ServerFrame::StatusUpdate { status, usage } => {
                let mut events = Vec::new();
                match status.as_deref().unwrap_or_default() {
                    "in_progress" => {
                        self.turn.mark_model_active();
                        events.push(ServerEvent::InteractionStatus {
                            event_id: new_event_id(),
                            status: InteractionStatus::InProgress,
                        });
                    }
                    "requires_action" => {
                        self.turn.on_requires_action();
                        events.push(ServerEvent::InteractionStatus {
                            event_id: new_event_id(),
                            status: InteractionStatus::InProgress,
                        });
                    }
                    "idle" => {
                        if !self.has_open_user_transcript() {
                            self.speech_active = false;
                        }
                        let close_turn = self.turn.finish_idle();
                        if close_turn {
                            events
                                .push(ServerEvent::GenerationComplete { event_id: new_event_id() });
                            events.push(ServerEvent::ResponseDone {
                                event_id: new_event_id(),
                                response: json!({ "usageDeferred": true }),
                            });
                        }
                        events.push(ServerEvent::InteractionStatus {
                            event_id: new_event_id(),
                            status: InteractionStatus::Idle,
                        });
                        events.push(ServerEvent::ModelWaitingForInput { event_id: new_event_id() });
                    }
                    "completed" | "cancelled" | "canceled" | "failed" => {
                        self.speech_active = false;
                        self.turn.clear_model_active();
                        events.push(ServerEvent::InteractionStatus {
                            event_id: new_event_id(),
                            status: InteractionStatus::Idle,
                        });
                    }
                    _ => {
                        events.push(ServerEvent::InteractionStatus {
                            event_id: new_event_id(),
                            status: InteractionStatus::Unknown,
                        });
                    }
                }
                // Live Interactions `gemini-live-1` delivers session-cumulative usage
                // inside `interaction.status_update` (empirical finding #4209 Q5).
                if let Some(usage) = usage {
                    events.push(make_usage_event(usage));
                }
                Ok(FrameOutcome::events(events))
            }

            ServerFrame::UsageUpdate { usage } => {
                Ok(FrameOutcome::events(usage.into_iter().map(make_usage_event).collect()))
            }

            ServerFrame::RequiresReconnection { time_left, rotation_window } => Ok(FrameOutcome {
                events: vec![ServerEvent::PlannedRotation { time_left }],
                lifecycle_event: None,
                extra_effect: rotation_window.map(IngestEffect::SetPlannedRotation),
            }),

            ServerFrame::Terminal { kind, usage } => {
                let lifecycle_event = match kind {
                    ServerTerminalKind::Completed => LifecycleEvent::ServerCompleted,
                    ServerTerminalKind::Cancelled => LifecycleEvent::ServerCancelled,
                };
                Ok(FrameOutcome {
                    events: usage.into_iter().map(make_usage_event).collect(),
                    lifecycle_event: Some(lifecycle_event),
                    extra_effect: Some(IngestEffect::ClearPlannedRotation),
                })
            }

            ServerFrame::Error(wire_err) => {
                if wire_err.is_expired() {
                    return Err(RealtimeError::InteractionExpired);
                }
                Ok(FrameOutcome::events(vec![ServerEvent::Error {
                    event_id: new_event_id(),
                    error: wire_err.into_error_info(),
                }]))
            }

            ServerFrame::Ignored => Ok(FrameOutcome::default()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_step_invariants_are_total_and_monotonic() {
        use EndOutcome::*;
        use EndingPhase::*;
        use LifecycleEffect::*;
        use LifecycleEvent::*;
        use PendingEnd::*;
        use SessionLifecycle::*;

        // Complete path: Active -> Claimed(Complete) -> Flushing(Complete) -> DrainingComplete -> Completed
        let (s, e) = step(Active, BeginEnd(Complete));
        assert!(matches!(s, Ending(Claimed(Complete))));
        assert_eq!(e, Proceed);
        let (s, e) = step(s, BeginEnd(Detach));
        assert!(matches!(s, Ending(Claimed(Complete))));
        assert_eq!(e, Rejected);
        let (s, e) = step(s, WriterFlushed);
        assert!(matches!(s, Ending(Claimed(Complete))));
        assert_eq!(e, None);
        let (s, e) = step(s, WriterEnqueued);
        assert!(matches!(s, Ending(Flushing(Complete))));
        assert_eq!(e, None);
        let (s, e) = step(s, WriterFlushed);
        assert!(matches!(s, Ending(DrainingComplete)));
        assert_eq!(e, None);
        let (s, e) = step(s, DrainTimedOut);
        assert!(matches!(s, Ended(Completed)));
        assert_eq!(e, None);

        // Detach path: Active -> Claimed(Detach) -> Flushing(Detach) -> Detached (never drains)
        let (s, e) = step(Active, BeginEnd(Detach));
        assert!(matches!(s, Ending(Claimed(Detach))));
        assert_eq!(e, Proceed);
        let (s, e) = step(s, WriterEnqueued);
        assert!(matches!(s, Ending(Flushing(Detach))));
        assert_eq!(e, None);
        let (s, e) = step(s, DrainTimedOut);
        assert!(matches!(s, Ending(Flushing(Detach))));
        assert_eq!(e, None);
        let (s, e) = step(s, WriterFlushed);
        assert!(matches!(s, Ended(Detached)));
        assert_eq!(e, None);

        // Idempotency + rejection on terminal states
        assert_eq!(step(Ended(Completed), BeginEnd(Complete)).1, AlreadyDone);
        assert_eq!(step(Ended(Detached), BeginEnd(Detach)).1, AlreadyDone);
        assert_eq!(step(Ended(Completed), BeginEnd(Detach)).1, Rejected);

        // RAII guard drop & writer failure
        assert!(matches!(step(Ending(Claimed(Complete)), GuardDropped), (Active, None)));
        assert!(matches!(
            step(Ending(Flushing(Detach)), GuardDropped),
            (Ended(Aborted(Option::None)), AbortTransport)
        ));
        assert!(matches!(
            step(Ending(DrainingComplete), GuardDropped),
            (Ended(Aborted(Option::None)), AbortTransport)
        ));
        assert!(matches!(
            step(Ending(Flushing(Complete)), WriterFailed),
            (Ended(Aborted(Option::None)), AbortTransport)
        ));

        // Handoff + close() vs Ending race closure
        assert!(matches!(
            step(Active, BeginHandoff),
            (Handoff, SendBestEffort(ControlFrame::Disconnect))
        ));
        assert!(matches!(step(Handoff, CloseRequested), (Handoff, None)));
        assert!(matches!(
            step(Active, CloseRequested),
            (Ended(Aborted(Option::None)), SendBestEffort(ControlFrame::Cancel))
        ));
        assert!(matches!(
            step(Ending(Flushing(Complete)), CloseRequested),
            (Ended(Aborted(Some(RealtimeError::SessionClosed))), AbortTransport)
        ));
        assert!(matches!(
            step(Ending(DrainingComplete), CloseRequested),
            (Ended(Aborted(Some(RealtimeError::SessionClosed))), AbortTransport)
        ));

        // Server terminal frames & drain error
        assert!(matches!(step(Active, ServerCompleted), (Ended(Completed), None)));
        assert!(matches!(
            step(Ending(DrainingComplete), LifecycleEvent::ServerCancelled),
            (Ended(Completed), None)
        ));
        assert!(matches!(
            step(Active, LifecycleEvent::ServerCancelled),
            (Ended(EndOutcome::ServerCancelled), None)
        ));
        assert!(matches!(
            step(Ending(Flushing(Detach)), LifecycleEvent::ServerCancelled),
            (Ended(Aborted(Option::None)), None)
        ));
        assert!(matches!(
            step(Ending(DrainingComplete), ServerExpired),
            (Ended(Expired), AbortTransport)
        ));
        assert!(matches!(step(Handoff, ServerExpired), (Ended(Expired), None)));
        assert!(matches!(
            step(Ending(DrainingComplete), DrainError(RealtimeError::Protocol("boom".into()))),
            (Ended(Aborted(Some(RealtimeError::Protocol(_)))), AbortTransport)
        ));

        // Exhaustive monotonicity sweep: 6 EndOutcome variants x 13 LifecycleEvents (78 pairs).
        let terminal_states = [
            Completed,
            Detached,
            EndOutcome::ServerCancelled,
            Expired,
            Aborted(Option::None),
            Aborted(Some(RealtimeError::SessionClosed)),
        ];
        for outcome in terminal_states {
            let expected_discriminant = std::mem::discriminant(&outcome);
            let events = vec![
                BeginEnd(Complete),
                BeginEnd(Detach),
                WriterEnqueued,
                WriterFlushed,
                WriterFailed,
                GuardDropped,
                BeginHandoff,
                CloseRequested,
                ServerCompleted,
                LifecycleEvent::ServerCancelled,
                ServerExpired,
                DrainError(RealtimeError::SessionClosed),
                DrainTimedOut,
            ];
            for ev in events {
                let (next, eff) = step(Ended(outcome.clone()), ev);
                match next {
                    Ended(after) => {
                        assert_eq!(std::mem::discriminant(&after), expected_discriminant);
                    }
                    other => panic!("terminal Ended({outcome:?}) escaped into {other:?}"),
                }
                assert!(matches!(eff, None | AlreadyDone | Rejected));
            }
        }
    }

    #[test]
    fn interrupted_frame_atomically_fences_is_turn_idle_and_marks_calls_drop_stale() {
        let mut core = ProtocolCore::new(true);
        assert!(core.is_turn_idle());

        // Start model audio + emit function call.
        let (res, out) =
            core.ingest_frame(Ok(ServerFrame::AudioStart { stream_id: "s1".into() }), 0);
        res.unwrap();
        let _ = out;
        let (res, out) = core.ingest_frame(
            Ok(ServerFrame::FunctionCall {
                call_id: "call_1".into(),
                name: "lookup".into(),
                arguments: json!({}),
            }),
            0,
        );
        res.unwrap();
        let _ = out;
        assert_eq!(
            core.begin_tool_response("call_1").unwrap(),
            ToolResponsePlan::Send { name: "lookup".into() }
        );
        // Concurrent second send while `Sending` drops cleanly as stale.
        assert_eq!(core.begin_tool_response("call_1").unwrap(), ToolResponsePlan::DropStale);
        // Rollback restores `Pending` for retry/recovery.
        core.rollback_tool_response_send("call_1");

        // Barge-in `output.interrupted` clears model turn, arms `speech_active = true`,
        // and moves `call_1` to `abandoned_calls` (`DropStale`) with zero heap allocation
        // on `IngestOutcome::Applied(Vec::new())`.
        let (res, out) = core.ingest_frame(Ok(ServerFrame::OutputInterrupted), 0);
        res.unwrap();
        assert_eq!(out, IngestOutcome::Applied(Vec::new()));
        assert!(!core.is_turn_idle());
        assert_eq!(core.begin_tool_response("call_1").unwrap(), ToolResponsePlan::DropStale);

        // Truly unknown `call_id` fails closed with `Err(Protocol)` (never `"name": ""`).
        let err = core.begin_tool_response("call_bogus").unwrap_err();
        assert!(matches!(err, RealtimeError::Protocol(_)), "{err:?}");

        // User transcript completes -> idle restored.
        let (res, out) = core.ingest_frame(
            Ok(ServerFrame::TranscriptStart {
                transcript_id: Some("u1".into()),
                source: Some("user".into()),
            }),
            0,
        );
        res.unwrap();
        let _ = out;
        let (res, out) = core
            .ingest_frame(Ok(ServerFrame::TranscriptStop { transcript_id: Some("u1".into()) }), 0);
        res.unwrap();
        let _ = out;
        assert!(core.is_turn_idle());
    }

    #[test]
    fn pending_calls_fail_closed_on_overflow_and_survive_failed_enqueue_peek() {
        let mut core = ProtocolCore::with_limits(true, 2, 4);
        for (id, name) in [("c1", "fn_one"), ("c2", "fn_two")] {
            let (res, out) = core.ingest_frame(
                Ok(ServerFrame::FunctionCall {
                    call_id: id.into(),
                    name: name.into(),
                    arguments: json!({}),
                }),
                0,
            );
            res.unwrap();
            let _ = out;
        }

        // Overflow fails closed instead of evicting `c1`.
        let (res, out) = core.ingest_frame(
            Ok(ServerFrame::FunctionCall {
                call_id: "c3".into(),
                name: "fn_three".into(),
                arguments: json!({}),
            }),
            0,
        );
        assert_eq!(out, IngestOutcome::Applied(Vec::new()));
        let err = res.unwrap_err();
        assert!(matches!(err, RealtimeError::Protocol(_)), "{err:?}");

        // Begin send marks `Sending` (deduplicating concurrent callers), yet
        // snapshot flattens back to `Pending` for warm recovery carry-over.
        assert_eq!(
            core.begin_tool_response("c1").unwrap(),
            ToolResponsePlan::Send { name: "fn_one".into() }
        );
        assert_eq!(core.begin_tool_response("c1").unwrap(), ToolResponsePlan::DropStale);
        let snap = core.snapshot_tool_correlation();
        // Rollback on the original session restores `Pending` as well.
        core.rollback_tool_response_send("c1");
        assert_eq!(
            core.begin_tool_response("c1").unwrap(),
            ToolResponsePlan::Send { name: "fn_one".into() }
        );
        let mut recovered = ProtocolCore::with_limits(true, 2, 4);
        recovered.restore_tool_correlation(snap);
        assert_eq!(
            recovered.begin_tool_response("c1").unwrap(),
            ToolResponsePlan::Send { name: "fn_one".into() }
        );
        recovered.commit_tool_response_sent("c1");
        // Post-commit duplicate drops cleanly via settled tombstone instead of
        // failing as unknown or starting a duplicate paid turn.
        assert_eq!(recovered.begin_tool_response("c1").unwrap(), ToolResponsePlan::DropStale);
        // Truly unknown `call_id` still fails closed.
        assert!(recovered.begin_tool_response("c_unknown").is_err());
        assert!(!recovered.is_turn_idle(), "committed tool response marks model_turn_active");
    }

    #[test]
    fn audio_decoded_outside_lock_is_dropped_if_suppression_starts_before_ingest() {
        let mut core = ProtocolCore::new(true);
        // Drain all pre-existing events.
        while core.pop_event().is_some() {}

        // Step 1 & 2 outside lock: parse and decode base64 while active.
        let frame = ServerFrame::parse(r#"{"event_type":"output.audio.append","data":"AAAA"}"#)
            .unwrap()
            .decode_outside_lock(core.is_monotonically_suppressing_output());

        // Intervening `complete_silently()` claims `Ending(Claimed(Complete))`.
        assert_eq!(
            core.apply_lifecycle(LifecycleEvent::BeginEnd(PendingEnd::Complete)),
            LifecycleEffect::Proceed
        );

        // Step 3 inside single lock: `ingest_frame` sees `is_suppressing_output()` and
        // drops the decoded audio without pushing into `event_queue`.
        let (res, out) = core.ingest_frame(Ok(frame), 52);
        res.unwrap();
        assert_eq!(out, IngestOutcome::Applied(Vec::new()));
        assert!(core.pop_event().is_none(), "no AudioDelta may leak after BeginEnd(Complete)");
    }

    #[test]
    fn malformed_audio_base64_during_draining_complete_does_not_abort_drain() {
        let mut core = ProtocolCore::new(true);
        while core.pop_event().is_some() {}

        assert_eq!(
            core.apply_lifecycle(LifecycleEvent::BeginEnd(PendingEnd::Complete)),
            LifecycleEffect::Proceed
        );
        let _ = core.apply_lifecycle(LifecycleEvent::WriterEnqueued);
        let _ = core.apply_lifecycle(LifecycleEvent::WriterFlushed);

        // Even if Step 2 decoded invalid base64 right before suppression began (or left it
        // deferred), `DrainingComplete` drops trailing audio without failing the drain.
        let bad_decoded =
            ServerFrame::parse(r#"{"event_type":"output.audio.append","data":"%%%not-base64%%%"}"#)
                .unwrap()
                .decode_outside_lock(false);
        let (res, out) = core.ingest_frame(Ok(bad_decoded), 64);
        res.expect("suppressed malformed audio frame must not abort DrainingComplete");
        assert_eq!(out, IngestOutcome::Applied(Vec::new()));

        let bad_deferred =
            ServerFrame::parse(r#"{"event_type":"output.audio.append","data":"%%%not-base64%%%"}"#)
                .unwrap()
                .decode_outside_lock(core.is_monotonically_suppressing_output());
        let (res, out) = core.ingest_frame(Ok(bad_deferred), 64);
        res.expect("deferred malformed audio frame must not abort DrainingComplete");
        assert_eq!(out, IngestOutcome::Applied(Vec::new()));

        // Malformed trailing JSON is ignored ONLY in DrainingComplete (with metadata signal).
        let (res, out) = core.ingest_frame(ServerFrame::parse("{truncated-json"), 15);
        res.expect("malformed trailing JSON in DrainingComplete must be ignored");
        assert_eq!(out, IngestOutcome::IgnoredMalformedDrain { bytes: 15 });

        let _ = core.apply_lifecycle(LifecycleEvent::DrainTimedOut);
        assert!(core.complete_outcome().unwrap());

        // Contrast: malformed JSON in Active or Claimed(Complete) fails loudly.
        let mut active_core = ProtocolCore::new(true);
        let (res, out) = active_core.ingest_frame(ServerFrame::parse("{bad"), 4);
        assert!(res.is_err());
        assert_eq!(out, IngestOutcome::Applied(Vec::new()));
        let _ = active_core.apply_lifecycle(LifecycleEvent::BeginEnd(PendingEnd::Complete));
        let (res, out) = active_core.ingest_frame(ServerFrame::parse("{bad"), 4);
        assert!(res.is_err());
        assert_eq!(out, IngestOutcome::Applied(Vec::new()));
    }

    #[test]
    fn tool_correlation_suppresses_same_socket_duplicates_and_reemits_after_restore() {
        let mut core = ProtocolCore::with_limits(true, 4, 8);
        while core.pop_event().is_some() {}

        let call = |id: &str, name: &str| ServerFrame::FunctionCall {
            call_id: id.into(),
            name: name.into(),
            arguments: json!({}),
        };

        // Same-socket duplicate after OutputInterrupted is suppressed (run first so
        // OutputInterrupted does not drain c_active or c_settled).
        core.ingest_frame(Ok(call("c_int", "fn_i")), 0).0.unwrap();
        assert!(matches!(core.pop_event(), Some(ServerEvent::FunctionCallDone { .. })));
        core.ingest_frame(Ok(ServerFrame::OutputInterrupted), 0).0.unwrap();
        while core.pop_event().is_some() {}
        core.ingest_frame(Ok(call("c_int", "fn_i")), 0).0.unwrap();
        assert!(core.pop_event().is_none());

        // Same-socket duplicate after SettledThisSocket is suppressed.
        core.ingest_frame(Ok(call("c_settled", "fn_s")), 0).0.unwrap();
        assert!(matches!(core.pop_event(), Some(ServerEvent::FunctionCallDone { .. })));
        assert_eq!(
            core.begin_tool_response("c_settled").unwrap(),
            ToolResponsePlan::Send { name: "fn_s".into() }
        );
        core.commit_tool_response_sent("c_settled");
        core.ingest_frame(Ok(call("c_settled", "fn_s")), 0).0.unwrap();
        assert!(core.pop_event().is_none());

        // First call emits; same-socket duplicates while Pending and Sending are suppressed.
        core.ingest_frame(Ok(call("c_active", "fn_a")), 0).0.unwrap();
        assert!(matches!(core.pop_event(), Some(ServerEvent::FunctionCallDone { .. })));
        core.ingest_frame(Ok(call("c_active", "fn_a")), 0).0.unwrap();
        assert!(core.pop_event().is_none());
        assert_eq!(
            core.begin_tool_response("c_active").unwrap(),
            ToolResponsePlan::Send { name: "fn_a".into() }
        );
        core.ingest_frame(Ok(call("c_active", "fn_a")), 0).0.unwrap();
        assert!(core.pop_event().is_none());

        // Snapshot -> restore onto a warm-reattached socket.
        let snap = core.snapshot_tool_correlation();
        let mut restored = ProtocolCore::with_limits(true, 4, 8);
        while restored.pop_event().is_some() {}
        restored.restore_tool_correlation(snap);

        // Restored active call emits once, flips to CurrentSocket, then suppresses duplicates.
        restored.ingest_frame(Ok(call("c_active", "fn_a")), 0).0.unwrap();
        assert!(matches!(restored.pop_event(), Some(ServerEvent::FunctionCallDone { .. })));
        restored.ingest_frame(Ok(call("c_active", "fn_a")), 0).0.unwrap();
        assert!(restored.pop_event().is_none());

        // Restored SettledPriorSocket call promotes back to Active and emits for CallLedger::Reanswer.
        restored.ingest_frame(Ok(call("c_settled", "fn_s")), 0).0.unwrap();
        assert!(matches!(restored.pop_event(), Some(ServerEvent::FunctionCallDone { .. })));
        assert_eq!(
            restored.begin_tool_response("c_settled").unwrap(),
            ToolResponsePlan::Send { name: "fn_s".into() }
        );

        // Interrupted tombstone remains suppressed across restore.
        restored.ingest_frame(Ok(call("c_int", "fn_i")), 0).0.unwrap();
        assert!(restored.pop_event().is_none());
    }

    #[test]
    fn terminal_frame_bundles_final_usage_and_lifecycle_event_atomically() {
        let mut core = ProtocolCore::new(true);
        let raw = r#"{"event_type":"interaction.completed","usage":{"total_input_tokens":10,"total_output_tokens":5,"total_tokens":15}}"#;
        let frame = ServerFrame::parse(raw).unwrap();
        let (res, out) = core.ingest_frame(Ok(frame), raw.len());
        res.unwrap();
        assert_eq!(
            out,
            IngestOutcome::Applied(vec![
                IngestEffect::ClearPlannedRotation,
                IngestEffect::NotifyWaiters,
            ])
        );
        assert!(core.is_gracefully_ended());
        assert!(matches!(core.pop_event(), Some(ServerEvent::Usage { .. })));
    }

    #[test]
    fn full_duplex_model_audio_preserves_speech_active_while_user_transcript_is_open() {
        let mut core = ProtocolCore::new(true);

        // User starts speaking (transcript open).
        core.ingest_frame(
            Ok(ServerFrame::TranscriptStart {
                transcript_id: Some("t-user-1".into()),
                source: Some("user".into()),
            }),
            0,
        )
        .0
        .unwrap();
        assert!(!core.is_turn_idle(), "open user transcript must hold session non-idle");

        // Interleaved full-duplex model backchannel audio arrives while user is still speaking.
        core.ingest_frame(Ok(ServerFrame::AudioStart { stream_id: "s-backchannel".into() }), 0)
            .0
            .unwrap();
        core.ingest_frame(
            Ok(ServerFrame::AudioAppend {
                stream_id: Some("s-backchannel".into()),
                payload: super::super::wire::AudioPayload::Decoded(Ok(vec![0, 1, 2, 3])),
            }),
            0,
        )
        .0
        .unwrap();
        core.ingest_frame(
            Ok(ServerFrame::AudioStop { stream_id: Some("s-backchannel".into()) }),
            0,
        )
        .0
        .unwrap();
        core.ingest_frame(
            Ok(ServerFrame::StatusUpdate { status: Some("idle".into()), usage: None }),
            0,
        )
        .0
        .unwrap();

        assert!(
            core.speech_active,
            "overlapping AudioStart/AudioAppend must not clear speech_active while user transcript is open"
        );
        assert!(!core.is_turn_idle(), "session must stay non-idle until user TranscriptStop");

        // Closing the user transcript releases speech_active and restores turn idleness.
        core.ingest_frame(
            Ok(ServerFrame::TranscriptStop { transcript_id: Some("t-user-1".into()) }),
            0,
        )
        .0
        .unwrap();
        assert!(!core.speech_active);
        assert!(core.is_turn_idle());
    }

    #[test]
    fn active_session_error_frame_redacts_refusals_and_preserves_non_refusal_errors() {
        let mut core = ProtocolCore::new(true);
        let cap_raw = r#"{"event_type":"error","error":{"code":403,"status":"PERMISSION_DENIED","details":[{"reason":"SPEND_CAP_BREACHED"}],"message":"Spend cap breached for project: projects/360365119564"}}"#;
        let cap_frame = ServerFrame::parse(cap_raw).unwrap();
        core.ingest_frame(Ok(cap_frame), cap_raw.len()).0.unwrap();
        match core.pop_event() {
            Some(ServerEvent::Error { error, .. }) => {
                assert_eq!(error.error_type, "provider_refused");
                assert_eq!(error.code.as_deref(), Some("spend_cap_breached"));
                assert!(error.message.contains("PERMISSION_DENIED"), "{error:?}");
                assert!(error.message.contains("SPEND_CAP_BREACHED"), "{error:?}");
                assert!(!error.message.contains("360365119564"), "{error:?}");
            }
            other => panic!("expected redacted ServerEvent::Error, got {other:?}"),
        }

        let auth_raw = r#"{"event_type":"error","error":{"code":"UNAUTHENTICATED","message":"bad key AIzaSyLeakSecret987654321"}}"#;
        let auth_frame = ServerFrame::parse(auth_raw).unwrap();
        core.ingest_frame(Ok(auth_frame), auth_raw.len()).0.unwrap();
        match core.pop_event() {
            Some(ServerEvent::Error { error, .. }) => {
                assert_eq!(error.error_type, "auth");
                assert_eq!(error.code.as_deref(), Some("auth_rejected"));
                assert!(error.message.contains("UNAUTHENTICATED"), "{error:?}");
                assert!(!error.message.contains("AIzaSyLeakSecret"), "{error:?}");
            }
            other => panic!("expected redacted auth ServerEvent::Error, got {other:?}"),
        }

        let non_refusal_raw = r#"{"event_type":"error","error":{"code":"invalid_request","message":"Spend cap parameter not supported"}}"#;
        let non_refusal_frame = ServerFrame::parse(non_refusal_raw).unwrap();
        core.ingest_frame(Ok(non_refusal_frame), non_refusal_raw.len()).0.unwrap();
        match core.pop_event() {
            Some(ServerEvent::Error { error, .. }) => {
                assert_eq!(error.error_type, "invalid_request");
                assert_eq!(error.code.as_deref(), Some("invalid_request"));
                assert_eq!(error.message, "Spend cap parameter not supported");
            }
            other => panic!("expected raw non-refusal ServerEvent::Error, got {other:?}"),
        }

        let expired_raw = r#"{"event_type":"error","error":{"code":404,"status":"NOT_FOUND","details":[{"reason":"SPEND_CAP_BREACHED"}],"message":"Interaction not found"}}"#;
        let expired_frame = ServerFrame::parse(expired_raw).unwrap();
        assert!(matches!(
            core.ingest_frame(Ok(expired_frame), expired_raw.len()).0,
            Err(RealtimeError::InteractionExpired)
        ));
    }
}
