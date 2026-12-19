//! Gemini Live Interactions API provider (`models/gemini-live-1`).
//!
//! Connects to Google's stateful Live Interactions endpoints (`POST /v1beta/interactions`
//! followed by `wss://generativelanguage.googleapis.com/v1beta/interactions/live`) completely
//! isolated from legacy `BidiGenerateContent` (`feature = "gemini"`).
//!
//! # Lifecycle
//!
//! 1. [`GeminiInteractionsModel::connect`] posts session configuration to
//!    `POST /v1beta/interactions` (`"store": false` by default) to obtain an immutable
//!    `interaction.id`, then opens the WebSocket stream and exchanges
//!    `interaction.connect` -> `interaction.connected`.
//! 2. [`GeminiInteractionsModel::attach`] re-attaches directly to an existing detached
//!    `interaction.id` without creating a new interaction.
//! 3. [`RealtimeSession::complete_silently`] ends the interaction without eliciting
//!    additional model speech (sending `interaction.complete` under `"minimal"` / omitted
//!    thinking and `interaction.cancel` when background thinking is active), buffering any
//!    final server usage report for subsequent [`RealtimeSession::next_event`] reads.
//! 4. [`RealtimeSession::suspend_detached`] sends `interaction.disconnect` and closes the
//!    local transport while leaving server-side state resident for up to 1 hour.
//! 5. [`RealtimeSession::close`] sends `interaction.cancel` whenever the interaction was
//!    neither completed nor detached, preventing orphaned server-side sessions.
//!
//! # Example
//!
//! ```rust,no_run
//! # #[cfg(feature = "gemini-interactions")]
//! # #[tokio::main]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use adk_realtime::gemini::{GeminiInteractionsBackend, GeminiInteractionsModel};
//! use adk_realtime::{RealtimeConfig, RealtimeModel};
//!
//! let backend = GeminiInteractionsBackend::studio(std::env::var("GEMINI_API_KEY")?);
//! let model = GeminiInteractionsModel::with_default_model(backend);
//! let config = RealtimeConfig::default()
//!     .with_instruction("Answer concisely.")
//!     .with_voice("Puck");
//!
//! let session = model.connect(config).await?;
//! session.complete_silently().await?;
//! # Ok(())
//! # }
//! # #[cfg(not(feature = "gemini-interactions"))]
//! # fn main() {}
//! ```

use std::collections::{HashMap, VecDeque};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use adk_core::{SchemaAdapter, SchemaCache};
use adk_gemini::schema_adapter::GeminiSchemaAdapter;
use async_trait::async_trait;
use base64::Engine;
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, Stream, StreamExt};
use parking_lot::Mutex as ParkingMutex;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Map, Value, json};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{HeaderName, HeaderValue};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tokio_util::sync::CancellationToken;

use crate::audio::{AudioChunk, AudioEncoding, AudioFormat};
use crate::config::{
    EndOfSpeechSensitivity, RealtimeConfig, StartOfSpeechSensitivity, ToolDefinition, VadMode,
};
use crate::error::{RealtimeError, Result};
use crate::events::{
    ClientEvent, ErrorInfo, InteractionStatus, ModalityTokenCount, ServerEvent, ToolResponse, Usage,
};
use crate::model::RealtimeModel;
use crate::recovery::supervisor::parse_duration_string;
use crate::recovery::{
    RealtimeRecovery, RecoveredSession, RecoveryCause, RecoveryContext, RecoveryContinuity,
    RecoveryDisposition,
};
use crate::session::{
    BoxedSession, ContextMutationOutcome, DisconnectReason, RealtimeLifecycle, RealtimeSession,
};

use super::{GEMINI_VOICES, normalize_model_id};

/// Default HTTP base URL for Gemini Live Interactions (`v1beta`).
pub const GEMINI_INTERACTIONS_HTTP_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";

/// Default WebSocket URL for Gemini Live Interactions (`v1beta`).
pub const GEMINI_INTERACTIONS_WS_URL: &str =
    "wss://generativelanguage.googleapis.com/v1beta/interactions/live";

/// Default GA Live Interactions model identifier.
pub const GEMINI_INTERACTIONS_DEFAULT_MODEL: &str = "models/gemini-live-1";

const WRITER_CHANNEL_CAPACITY: usize = 256;
const MAX_CALL_NAMES_CAPACITY: usize = 1000;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const COMPLETE_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const WRITER_ENQUEUE_TIMEOUT: Duration = Duration::from_millis(500);
const WRITER_JOIN_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingEnd {
    Complete,
    Detach,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndingPhase {
    /// Won `Active -> Ending`, not yet in writer queue (cancel rolls back to `Active`).
    Claimed(PendingEnd),
    /// Enqueued to writer, awaiting sink flush ack (cancel aborts transport).
    Flushing(PendingEnd),
    /// `interaction.complete`/`cancel` flushed; draining trailing frames for final `Usage`.
    DrainingComplete,
}

#[derive(Debug, Clone)]
enum EndOutcome {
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
enum SessionLifecycle {
    Active,
    Ending(EndingPhase),
    /// Break-before-make single-client recovery handoff: writes rejected,
    /// `close()` skips `interaction.cancel`, recovery retries stay eligible.
    Handoff,
    /// Monotonic absorbing terminal state — once entered, never transitions out.
    Ended(EndOutcome),
}

enum LifecycleEvent {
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
enum LifecycleEffect {
    None,
    /// Caller won the `Active -> Ending` transition and owns sending the wire frame.
    Proceed,
    /// Idempotent hit on an already-committed matching end (`Completed` / `Detached`).
    AlreadyDone,
    /// Transition refused (another lifecycle op already owns the session).
    Rejected,
    /// `close()` / `detach_for_handoff()` should send a best-effort control frame.
    SendBestEffort(&'static str),
    /// Post-enqueue cancel or aborted pending op: mark transport closed & wake readers.
    AbortTransport,
}

/// Pure total Mealy transition function governing [`GeminiInteractionsSession`] lifecycle.
fn step(state: SessionLifecycle, event: LifecycleEvent) -> (SessionLifecycle, LifecycleEffect) {
    use EndOutcome::*;
    use EndingPhase::*;
    use LifecycleEffect::*;
    use LifecycleEvent::*;
    use PendingEnd::*;
    use SessionLifecycle::*;

    match state {
        Active => match event {
            BeginEnd(kind) => (Ending(Claimed(kind)), Proceed),
            BeginHandoff => (Handoff, SendBestEffort("interaction.disconnect")),
            CloseRequested => (Ended(Aborted(Option::None)), SendBestEffort("interaction.cancel")),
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

struct LifecycleState {
    phase: SessionLifecycle,
    transport_open: bool,
    event_queue: VecDeque<ServerEvent>,
}

enum PollLifecycle {
    Event(ServerEvent),
    Error(RealtimeError),
    Closed,
    ReadTransport,
}

struct LifecycleCell {
    state: ParkingMutex<LifecycleState>,
    changed: tokio::sync::Notify,
}

impl LifecycleCell {
    fn new() -> Self {
        Self {
            state: ParkingMutex::new(LifecycleState {
                phase: SessionLifecycle::Active,
                transport_open: true,
                event_queue: VecDeque::new(),
            }),
            changed: tokio::sync::Notify::new(),
        }
    }

    fn apply(&self, event: LifecycleEvent) -> LifecycleEffect {
        self.apply_with_events(event, std::iter::empty())
    }

    fn apply_with_events(
        &self,
        event: LifecycleEvent,
        events: impl IntoIterator<Item = ServerEvent>,
    ) -> LifecycleEffect {
        let mut s = self.state.lock();
        let was_open = s.transport_open;
        s.event_queue.extend(events);
        let prev = std::mem::replace(&mut s.phase, SessionLifecycle::Active);
        let (next, mut effect) = step(prev, event);
        if matches!(next, SessionLifecycle::Handoff | SessionLifecycle::Ended(_)) {
            s.transport_open = false;
        }
        if matches!(effect, LifecycleEffect::SendBestEffort(_)) && !was_open {
            effect = LifecycleEffect::None;
        }
        s.phase = next;
        drop(s);
        self.changed.notify_waiters();
        effect
    }

    fn push_event(&self, event: ServerEvent) {
        self.state.lock().event_queue.push_back(event);
    }

    fn push_events(&self, events: impl IntoIterator<Item = ServerEvent>) {
        self.state.lock().event_queue.extend(events);
    }

    fn pop_event(&self) -> Option<ServerEvent> {
        self.state.lock().event_queue.pop_front()
    }

    fn mark_transport_closed(&self) {
        self.state.lock().transport_open = false;
        self.changed.notify_waiters();
    }

    fn is_transport_open(&self) -> bool {
        self.state.lock().transport_open
    }

    fn is_connected(&self) -> bool {
        let s = self.state.lock();
        s.transport_open
            && !matches!(s.phase, SessionLifecycle::Handoff | SessionLifecycle::Ended(_))
    }

    fn is_gracefully_ended(&self) -> bool {
        matches!(
            self.state.lock().phase,
            SessionLifecycle::Ended(
                EndOutcome::Completed | EndOutcome::Detached | EndOutcome::ServerCancelled
            )
        )
    }

    fn is_recovery_eligible(&self) -> bool {
        matches!(self.state.lock().phase, SessionLifecycle::Active | SessionLifecycle::Handoff)
    }

    fn is_expired(&self) -> bool {
        matches!(self.state.lock().phase, SessionLifecycle::Ended(EndOutcome::Expired))
    }

    fn is_suppressing_output(&self) -> bool {
        matches!(
            self.state.lock().phase,
            SessionLifecycle::Ending(
                EndingPhase::Claimed(PendingEnd::Complete)
                    | EndingPhase::Flushing(PendingEnd::Complete)
                    | EndingPhase::DrainingComplete
            ) | SessionLifecycle::Ended(EndOutcome::Completed)
        )
    }

    fn is_drain_done(&self) -> bool {
        let s = self.state.lock();
        !s.transport_open || matches!(s.phase, SessionLifecycle::Ended(_))
    }

    fn ensure_writable(&self) -> Result<()> {
        let s = self.state.lock();
        if !matches!(s.phase, SessionLifecycle::Active) {
            return Err(RealtimeError::SessionClosed);
        }
        if !s.transport_open {
            return Err(RealtimeError::NotConnected);
        }
        Ok(())
    }

    fn poll_lifecycle(&self) -> PollLifecycle {
        let mut s = self.state.lock();
        if let Some(ev) = s.event_queue.pop_front() {
            return PollLifecycle::Event(ev);
        }
        match s.phase {
            SessionLifecycle::Ended(EndOutcome::Expired) => {
                s.transport_open = false;
                PollLifecycle::Error(RealtimeError::InteractionExpired)
            }
            SessionLifecycle::Ended(_) | SessionLifecycle::Handoff => {
                s.transport_open = false;
                PollLifecycle::Closed
            }
            SessionLifecycle::Active | SessionLifecycle::Ending { .. } => {
                if s.transport_open {
                    PollLifecycle::ReadTransport
                } else {
                    PollLifecycle::Closed
                }
            }
        }
    }

    fn complete_outcome(&self) -> Result<bool> {
        let s = self.state.lock();
        match &s.phase {
            SessionLifecycle::Ended(EndOutcome::Completed) => Ok(true),
            SessionLifecycle::Ended(EndOutcome::Expired) => Err(RealtimeError::InteractionExpired),
            SessionLifecycle::Ended(EndOutcome::Aborted(Some(err))) => Err(err.clone()),
            SessionLifecycle::Ended(EndOutcome::Aborted(None)) => Err(RealtimeError::SessionClosed),
            _ => Ok(false),
        }
    }

    fn detach_outcome(&self) -> Result<bool> {
        let s = self.state.lock();
        match &s.phase {
            SessionLifecycle::Ended(EndOutcome::Detached) => Ok(true),
            SessionLifecycle::Ended(EndOutcome::Expired) => Err(RealtimeError::InteractionExpired),
            SessionLifecycle::Ended(EndOutcome::Aborted(Some(err))) => Err(err.clone()),
            SessionLifecycle::Ended(EndOutcome::Aborted(None)) => Err(RealtimeError::SessionClosed),
            _ => Ok(false),
        }
    }
}

struct OutboundCommand {
    message: Message,
    ack: Option<oneshot::Sender<Result<()>>>,
}

impl OutboundCommand {
    fn unacked(message: Message) -> Self {
        Self { message, ack: None }
    }
}

/// Cancel-safe guard for `complete_silently()` and `suspend_detached()`.
///
/// Delegates cancellation policy directly to [`step`] via
/// [`LifecycleEvent::GuardDropped`]:
/// - before enqueue (`enqueued == false`): rolls `Ending -> Active`;
/// - after enqueue (`enqueued == true`): transitions `Ending -> Ended(Aborted(None))`,
///   closes transport, and wakes blocked readers.
struct LifecycleSendGuard {
    lifecycle: Arc<LifecycleCell>,
    reader_cancel: CancellationToken,
    armed: bool,
}

impl LifecycleSendGuard {
    fn new(session: &GeminiInteractionsSession) -> Self {
        Self {
            lifecycle: Arc::clone(&session.lifecycle),
            reader_cancel: session.reader_cancel.clone(),
            armed: true,
        }
    }

    fn mark_enqueued(&self) {
        let _ = self.lifecycle.apply(LifecycleEvent::WriterEnqueued);
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for LifecycleSendGuard {
    fn drop(&mut self) {
        if self.armed
            && self.lifecycle.apply(LifecycleEvent::GuardDropped) == LifecycleEffect::AbortTransport
        {
            self.reader_cancel.cancel();
        }
    }
}

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;
type WsSink = SplitSink<WsStream, Message>;
type WsSource = SplitStream<WsStream>;

/// Authentication and endpoint configuration for Gemini Live Interactions.
#[derive(Clone)]
pub enum GeminiInteractionsBackend {
    /// AI Studio (`x-goog-api-key`) Live Interactions backend.
    Studio {
        /// Secret API key sent in the `x-goog-api-key` header.
        api_key: SecretString,
        /// Optional HTTP base URL override (defaults to [`GEMINI_INTERACTIONS_HTTP_BASE`]).
        http_base_url: Option<String>,
        /// Optional WebSocket URL override (defaults to [`GEMINI_INTERACTIONS_WS_URL`]).
        ws_url: Option<String>,
    },
}

impl std::fmt::Debug for GeminiInteractionsBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Studio { http_base_url, ws_url, .. } => f
                .debug_struct("Studio")
                .field("api_key", &"<redacted>")
                .field("http_base_url", http_base_url)
                .field("ws_url", ws_url)
                .finish(),
        }
    }
}

impl GeminiInteractionsBackend {
    /// Create a backend targeting AI Studio's default Live Interactions endpoints.
    ///
    /// # Example
    ///
    /// ```rust
    /// use adk_realtime::gemini::GeminiInteractionsBackend;
    ///
    /// let backend = GeminiInteractionsBackend::studio("test-key");
    /// assert!(format!("{backend:?}").contains("<redacted>"));
    /// ```
    pub fn studio(api_key: impl Into<String>) -> Self {
        Self::Studio {
            api_key: SecretString::from(api_key.into()),
            http_base_url: None,
            ws_url: None,
        }
    }

    /// Create an AI Studio backend with explicit HTTP and WebSocket base URLs
    /// (for local mocks or custom reverse proxies).
    pub fn studio_with_endpoints(
        api_key: impl Into<String>,
        http_base_url: impl Into<String>,
        ws_url: impl Into<String>,
    ) -> Self {
        Self::Studio {
            api_key: SecretString::from(api_key.into()),
            http_base_url: Some(http_base_url.into()),
            ws_url: Some(ws_url.into()),
        }
    }

    fn api_key(&self) -> &str {
        match self {
            Self::Studio { api_key, .. } => api_key.expose_secret(),
        }
    }

    fn interactions_create_url(&self) -> String {
        match self {
            Self::Studio { http_base_url, .. } => {
                let base = http_base_url
                    .as_deref()
                    .unwrap_or(GEMINI_INTERACTIONS_HTTP_BASE)
                    .trim_end_matches('/');
                format!("{base}/interactions")
            }
        }
    }

    fn websocket_url(&self) -> &str {
        match self {
            Self::Studio { ws_url, .. } => ws_url.as_deref().unwrap_or(GEMINI_INTERACTIONS_WS_URL),
        }
    }
}

/// Factory for Gemini Live Interactions sessions (`models/gemini-live-1`).
///
/// # Example
///
/// ```rust
/// use adk_realtime::RealtimeModel;
/// use adk_realtime::gemini::{GeminiInteractionsBackend, GeminiInteractionsModel};
///
/// let model = GeminiInteractionsModel::new(GeminiInteractionsBackend::studio("key"), "gemini-live-1");
/// assert_eq!(model.model_id(), "models/gemini-live-1");
/// ```
#[derive(Debug, Clone)]
pub struct GeminiInteractionsModel {
    backend: GeminiInteractionsBackend,
    model_id: String,
    complete_drain_timeout: Duration,
}

impl GeminiInteractionsModel {
    /// Create a Live Interactions model targeting `model_id`.
    ///
    /// A bare model name such as `"gemini-live-1"` is normalized to `"models/gemini-live-1"`.
    pub fn new(backend: GeminiInteractionsBackend, model_id: impl Into<String>) -> Self {
        Self {
            backend,
            model_id: normalize_model_id(&model_id.into()),
            complete_drain_timeout: COMPLETE_DRAIN_TIMEOUT,
        }
    }

    /// Create a Live Interactions model targeting [`GEMINI_INTERACTIONS_DEFAULT_MODEL`].
    pub fn with_default_model(backend: GeminiInteractionsBackend) -> Self {
        Self::new(backend, GEMINI_INTERACTIONS_DEFAULT_MODEL)
    }

    /// Override the post-`complete_silently` drain wait (test-only helper for
    /// fast hermetic silent-peer tests).
    #[cfg(any(test, feature = "recovery-test-utils"))]
    #[doc(hidden)]
    pub fn with_complete_drain_timeout(mut self, timeout: Duration) -> Self {
        self.complete_drain_timeout = timeout;
        self
    }

    /// Attach directly to an existing server-side interaction ID (for example,
    /// after [`RealtimeSession::suspend_detached`]) without creating a new
    /// interaction.
    ///
    /// `interaction.connect` does not push an `interaction.update` frame on
    /// attach (mid-response warm re-attach must remain quiescent), so `config`
    /// must match the interaction's currently active server-side configuration;
    /// it is stored locally as the diff baseline for subsequent
    /// [`RealtimeSession::mutate_context`] calls.
    ///
    /// # Errors
    ///
    /// Returns [`RealtimeError::InteractionExpired`] if the server reports the
    /// interaction ID has expired, ended, or does not exist.
    pub async fn attach(
        &self,
        interaction_id: impl Into<String>,
        config: RealtimeConfig,
    ) -> Result<BoxedSession> {
        let mut session = GeminiInteractionsSession::attach(
            self.backend.clone(),
            &self.model_id,
            interaction_id.into(),
            config,
        )
        .await?;
        session.complete_drain_timeout = self.complete_drain_timeout;
        Ok(Box::new(session))
    }
}

#[async_trait]
impl RealtimeModel for GeminiInteractionsModel {
    fn provider(&self) -> &str {
        "gemini"
    }

    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn supported_input_formats(&self) -> Vec<AudioFormat> {
        vec![AudioFormat::pcm16_16khz(), AudioFormat::g711_ulaw()]
    }

    fn supported_output_formats(&self) -> Vec<AudioFormat> {
        vec![AudioFormat::pcm16_24khz()]
    }

    fn available_voices(&self) -> Vec<&str> {
        GEMINI_VOICES.to_vec()
    }

    async fn connect(&self, config: RealtimeConfig) -> Result<BoxedSession> {
        let mut session =
            GeminiInteractionsSession::connect(self.backend.clone(), &self.model_id, config)
                .await?;
        session.complete_drain_timeout = self.complete_drain_timeout;
        Ok(Box::new(session))
    }
}

#[derive(Debug, Default)]
struct CallNamesMap {
    order: VecDeque<String>,
    map: HashMap<String, String>,
}

impl CallNamesMap {
    fn insert(&mut self, call_id: String, name: String) {
        if !self.map.contains_key(&call_id) {
            self.order.push_back(call_id.clone());
            if self.order.len() > MAX_CALL_NAMES_CAPACITY
                && let Some(oldest) = self.order.pop_front()
            {
                self.map.remove(&oldest);
            }
        }
        self.map.insert(call_id, name);
    }

    fn remove(&mut self, call_id: &str) -> Option<String> {
        let removed = self.map.remove(call_id);
        if removed.is_some() {
            self.order.retain(|id| id != call_id);
        }
        removed
    }

    fn len(&self) -> usize {
        self.map.len()
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }
}

#[derive(Debug, Clone)]
struct TranscriptBuffer {
    source: String,
    text: String,
}

#[derive(Debug, Default)]
struct StreamState {
    response_open: bool,
    emitted_output_in_turn: bool,
    model_turn_active: bool,
    active_audio_stream_id: Option<String>,
    transcripts: HashMap<String, TranscriptBuffer>,
}

impl StreamState {
    fn has_open_user_transcript(&self) -> bool {
        self.transcripts.values().any(|entry| entry.source == "user")
    }
}

/// Active Gemini Live Interactions session over WebSocket.
pub struct GeminiInteractionsSession {
    interaction_id: String,
    connected_ack_seen: Arc<AtomicBool>,
    lifecycle: Arc<LifecycleCell>,
    cancel_token: Arc<Mutex<CancellationToken>>,
    reader_cancel: CancellationToken,
    outbound_tx: mpsc::Sender<OutboundCommand>,
    writer_task: Arc<Mutex<Option<JoinHandle<()>>>>,
    receiver: Arc<Mutex<Option<WsSource>>>,
    last_disconnect: Arc<ParkingMutex<Option<DisconnectReason>>>,
    stream_state: Arc<ParkingMutex<StreamState>>,
    call_names: Arc<ParkingMutex<CallNamesMap>>,
    speech_active: Arc<AtomicBool>,
    activity_open: Arc<AtomicBool>,
    vad_manual: bool,
    thinking_active: bool,
    backend: GeminiInteractionsBackend,
    model_id: String,
    active_config: Arc<ParkingMutex<RealtimeConfig>>,
    replacement_deadline_tx: watch::Sender<Option<Instant>>,
    replacement_deadline_rx: watch::Receiver<Option<Instant>>,
    complete_drain_timeout: Duration,
}

impl GeminiInteractionsSession {
    /// Create a new live interaction via `POST /v1beta/interactions` and attach
    /// the WebSocket transport (`interaction.connect` -> `interaction.connected`).
    ///
    /// # Errors
    ///
    /// Returns [`RealtimeError::ConfigError`] when the configuration requests
    /// unsupported fields (such as `affective_dialog: Some(true)` or invalid
    /// `thinking_level`), [`RealtimeError::AuthError`] on authentication
    /// rejection, or [`RealtimeError::ConnectionError`] on transport failures.
    pub async fn connect(
        backend: GeminiInteractionsBackend,
        model: &str,
        config: RealtimeConfig,
    ) -> Result<Self> {
        adk_core::ensure_crypto_provider();
        let normalized_model = normalize_model_id(model);
        let create_body = build_create_request(&normalized_model, &config)?;
        let interaction_id = create_interaction(&backend, &create_body).await?;
        Self::attach_with_deadline(
            backend,
            &normalized_model,
            interaction_id,
            config,
            Instant::now() + HANDSHAKE_TIMEOUT,
            true,
        )
        .await
    }

    /// Attach a WebSocket transport to an existing live interaction ID.
    ///
    /// `interaction.connect` does not emit `interaction.update` during attach
    /// (preserving warm mid-response re-attachment quiescence), so `config`
    /// must reflect the interaction's active server-side configuration used as
    /// the diff baseline for future [`RealtimeSession::mutate_context`] calls.
    ///
    /// # Errors
    ///
    /// Returns [`RealtimeError::InteractionExpired`] when the server reports
    /// the interaction ID has expired, already ended, or is unknown.
    pub async fn attach(
        backend: GeminiInteractionsBackend,
        model: &str,
        interaction_id: String,
        config: RealtimeConfig,
    ) -> Result<Self> {
        adk_core::ensure_crypto_provider();
        let normalized_model = normalize_model_id(model);
        validate_config(&config)?;
        Self::attach_with_deadline(
            backend,
            &normalized_model,
            interaction_id,
            config,
            Instant::now() + HANDSHAKE_TIMEOUT,
            true,
        )
        .await
    }

    async fn attach_with_deadline(
        backend: GeminiInteractionsBackend,
        normalized_model: &str,
        interaction_id: String,
        config: RealtimeConfig,
        deadline: Instant,
        enqueue_session_created: bool,
    ) -> Result<Self> {
        if interaction_id.trim().is_empty() {
            return Err(RealtimeError::config("interaction_id must be non-empty"));
        }

        let ws_url = backend.websocket_url();
        let mut request = ws_url
            .into_client_request()
            .map_err(|e| RealtimeError::connection(format!("failed to build WS request: {e}")))?;
        let api_key = backend.api_key();
        if !api_key.is_empty() {
            let header_value = HeaderValue::from_str(api_key).map_err(|_| {
                RealtimeError::AuthError("API key contains invalid HTTP header bytes".to_string())
            })?;
            request.headers_mut().insert(HeaderName::from_static("x-goog-api-key"), header_value);
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(RealtimeError::Timeout(
                "deadline expired before Live Interactions WebSocket connect".to_string(),
            ));
        }

        let (ws_stream, _) = tokio::time::timeout(remaining, connect_async(request))
            .await
            .map_err(|_| {
                RealtimeError::Timeout("Live Interactions WebSocket connect timed out".to_string())
            })?
            .map_err(|e| RealtimeError::connection(format!("WebSocket connect error: {e}")))?;

        let (mut sink, mut source) = ws_stream.split();
        // Live Interactions `interaction.connect` uses `"id"` (not `"interaction_id"`).
        let connect_payload = json!({
            "event_type": "interaction.connect",
            "id": interaction_id,
        });
        let connect_text = serde_json::to_string(&connect_payload)?;
        sink.send(Message::Text(connect_text.into()))
            .await
            .map_err(|e| RealtimeError::connection(format!("failed to send connect frame: {e}")))?;

        // Wait for `interaction.connected` before reporting session readiness.
        let mut pre_queue = VecDeque::new();
        let connected_event = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let _ = sink.send(Message::Close(None)).await;
                return Err(RealtimeError::Timeout(
                    "timed out waiting for interaction.connected".to_string(),
                ));
            }
            let frame = tokio::time::timeout(left, source.next()).await.map_err(|_| {
                RealtimeError::Timeout("timed out waiting for interaction.connected".to_string())
            })?;
            match frame {
                Some(Ok(Message::Text(text))) => {
                    let value: Value = serde_json::from_str(&text)
                        .map_err(|e| RealtimeError::protocol(format!("invalid JSON frame: {e}")))?;
                    match value.get("event_type").and_then(Value::as_str) {
                        Some("interaction.connected") => break value,
                        Some("error") => {
                            let _ = sink.send(Message::Close(None)).await;
                            return Err(classify_wire_error(&value));
                        }
                        _ => {
                            // Preserve any frame arriving ahead of `interaction.connected`.
                            pre_queue.push_back(value);
                        }
                    }
                }
                Some(Ok(Message::Binary(bytes))) => {
                    let text = String::from_utf8(bytes.to_vec()).map_err(|e| {
                        RealtimeError::protocol(format!("invalid UTF-8 binary frame: {e}"))
                    })?;
                    let value: Value = serde_json::from_str(&text)
                        .map_err(|e| RealtimeError::protocol(format!("invalid JSON frame: {e}")))?;
                    match value.get("event_type").and_then(Value::as_str) {
                        Some("interaction.connected") => break value,
                        Some("error") => {
                            let _ = sink.send(Message::Close(None)).await;
                            return Err(classify_wire_error(&value));
                        }
                        _ => pre_queue.push_back(value),
                    }
                }
                Some(Ok(Message::Ping(payload))) => {
                    let _ = sink.send(Message::Pong(payload)).await;
                }
                Some(Ok(Message::Pong(_))) => {}
                Some(Ok(Message::Close(close_frame))) => {
                    let code = close_frame.as_ref().map(|f| u16::from(f.code));
                    let reason =
                        close_frame.as_ref().map(|f| f.reason.to_string()).unwrap_or_default();
                    if is_expired_message(&reason) {
                        return Err(RealtimeError::InteractionExpired);
                    }
                    return Err(RealtimeError::connection(format!(
                        "WebSocket closed before interaction.connected (code={code:?})"
                    )));
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    return Err(RealtimeError::connection(format!(
                        "WebSocket receive error during handshake: {e}"
                    )));
                }
                None => {
                    return Err(RealtimeError::connection(
                        "WebSocket stream ended before interaction.connected".to_string(),
                    ));
                }
            }
        };

        let lifecycle = Arc::new(LifecycleCell::new());
        let cancel_token = CancellationToken::new();
        let (outbound_tx, outbound_rx) = mpsc::channel(WRITER_CHANNEL_CAPACITY);
        let writer_task =
            spawn_writer_task(sink, outbound_rx, cancel_token.clone(), Arc::clone(&lifecycle));

        let vad_manual =
            config.turn_detection.as_ref().is_some_and(|vad| vad.mode == VadMode::None);
        let thinking_active = is_thinking_active(&config);
        let (replacement_deadline_tx, replacement_deadline_rx) = watch::channel(None);

        let session = Self {
            interaction_id: interaction_id.clone(),
            connected_ack_seen: Arc::new(AtomicBool::new(true)),
            lifecycle,
            cancel_token: Arc::new(Mutex::new(cancel_token)),
            reader_cancel: CancellationToken::new(),
            outbound_tx,
            writer_task: Arc::new(Mutex::new(Some(writer_task))),
            receiver: Arc::new(Mutex::new(Some(source))),
            last_disconnect: Arc::new(ParkingMutex::new(None)),
            stream_state: Arc::new(ParkingMutex::new(StreamState::default())),
            call_names: Arc::new(ParkingMutex::new(CallNamesMap::default())),
            speech_active: Arc::new(AtomicBool::new(false)),
            activity_open: Arc::new(AtomicBool::new(false)),
            vad_manual,
            thinking_active,
            backend,
            model_id: normalized_model.to_string(),
            active_config: Arc::new(ParkingMutex::new(config)),
            replacement_deadline_tx,
            replacement_deadline_rx,
            complete_drain_timeout: COMPLETE_DRAIN_TIMEOUT,
        };

        if enqueue_session_created {
            let mut session_payload = connected_event;
            if let Some(obj) = session_payload.as_object_mut() {
                obj.entry("id".to_string()).or_insert_with(|| Value::String(interaction_id));
            }
            session.lifecycle.push_event(ServerEvent::SessionCreated {
                event_id: uuid::Uuid::new_v4().to_string(),
                session: session_payload,
            });
        }
        for early in pre_queue {
            if let Ok(events) = session.translate_value(early) {
                session.lifecycle.push_events(events);
            }
        }

        Ok(session)
    }

    /// The immutable server-side Live Interaction identifier.
    pub fn interaction_id(&self) -> &str {
        &self.interaction_id
    }

    /// Whether the session is currently quiescent for a native `interaction.update`.
    ///
    /// Live Interactions accepts `interaction.update` both when idle and when paused
    /// at `function_call` / `requires_action` awaiting `function_result` (enabling
    /// stage-transition prompt/tool swaps before sending the tool result), while
    /// blocking updates during active caller speech or active model audio/generation.
    pub fn is_turn_idle(&self) -> bool {
        if self.speech_active.load(Ordering::SeqCst) || self.activity_open.load(Ordering::SeqCst) {
            return false;
        }
        let state = self.stream_state.lock();
        state.active_audio_stream_id.is_none()
            && !state.model_turn_active
            && !state.has_open_user_transcript()
    }

    async fn send_json(&self, payload: &Value) -> Result<()> {
        self.lifecycle.ensure_writable()?;
        let text = serde_json::to_string(payload)?;
        self.outbound_tx
            .send(OutboundCommand::unacked(Message::Text(text.into())))
            .await
            .map_err(|_| RealtimeError::connection("outbound WebSocket writer channel closed"))
    }

    async fn send_confirmed_control_frame(
        &self,
        guard: &LifecycleSendGuard,
        event_type: &str,
    ) -> Result<()> {
        if !self.lifecycle.is_transport_open() {
            return Err(RealtimeError::NotConnected);
        }
        let payload = json!({ "event_type": event_type });
        let text = serde_json::to_string(&payload)?;
        let (ack_tx, ack_rx) = oneshot::channel();
        let cmd = OutboundCommand { message: Message::Text(text.into()), ack: Some(ack_tx) };
        match tokio::time::timeout(WRITER_ENQUEUE_TIMEOUT, self.outbound_tx.send(cmd)).await {
            Ok(Ok(())) => {
                guard.mark_enqueued();
            }
            Ok(Err(_)) => {
                return Err(RealtimeError::connection(format!(
                    "outbound WebSocket writer channel closed before sending {event_type}"
                )));
            }
            Err(_) => {
                return Err(RealtimeError::Timeout(format!(
                    "timed out enqueueing {event_type} control frame"
                )));
            }
        }
        match tokio::time::timeout(WRITER_JOIN_TIMEOUT, ack_rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(err))) => Err(err),
            Ok(Err(_)) => Err(RealtimeError::connection(format!(
                "outbound WebSocket writer terminated before flushing {event_type}"
            ))),
            Err(_) => Err(RealtimeError::Timeout(format!(
                "timed out waiting for writer to flush {event_type}"
            ))),
        }
    }

    async fn send_control_best_effort(&self, event_type: &str) {
        let payload = json!({ "event_type": event_type });
        if let Ok(text) = serde_json::to_string(&payload) {
            let _ = tokio::time::timeout(
                WRITER_ENQUEUE_TIMEOUT,
                self.outbound_tx.send(OutboundCommand::unacked(Message::Text(text.into()))),
            )
            .await;
        }
    }

    async fn shutdown_writer(&self) {
        // Spawn cleanup onto an owned task so dropping the caller mid-await
        // (e.g. cancelling `complete_silently()` or `suspend_detached()` after
        // `LifecycleSendGuard::disarm()`) still cancels readers, stops the
        // writer task, and drops both `BiLock` socket halves deterministically.
        let lifecycle = Arc::clone(&self.lifecycle);
        let outbound_tx = self.outbound_tx.clone();
        let reader_cancel = self.reader_cancel.clone();
        let writer_task = Arc::clone(&self.writer_task);
        let cancel_token = Arc::clone(&self.cancel_token);
        let receiver = Arc::clone(&self.receiver);
        let handle = tokio::spawn(async move {
            lifecycle.mark_transport_closed();
            let enqueued_close =
                outbound_tx.try_send(OutboundCommand::unacked(Message::Close(None))).is_ok();

            // Wake any blocked `receive_raw()` reader before locking `receiver`
            // below so shutting down can never stall behind a reader holding the lock.
            reader_cancel.cancel();

            // Let the writer task flush any queued control frame (`interaction.disconnect` /
            // `interaction.cancel`) followed by `Message::Close` before cancelling its select!.
            let mut writer_guard = writer_task.lock().await;
            if let Some(mut handle) = writer_guard.take() {
                if !(enqueued_close
                    && tokio::time::timeout(WRITER_JOIN_TIMEOUT, &mut handle).await.is_ok())
                {
                    cancel_token.lock().await.cancel();
                    if tokio::time::timeout(WRITER_ENQUEUE_TIMEOUT, &mut handle).await.is_err() {
                        tracing::warn!(
                            "Gemini Live Interactions writer task stalled during shutdown; aborting"
                        );
                        handle.abort();
                        let _ = handle.await;
                    }
                }
            } else {
                cancel_token.lock().await.cancel();
            }
            drop(writer_guard);

            // Drop the `SplitStream` half deterministically once the writer task has
            // stopped so both `BiLock` halves release the underlying TLS/TCP socket
            // even if `ManagedState::Terminal` retains this session struct.
            *receiver.lock().await = None;
        });
        let _ = handle.await;
    }

    /// Detach the current transport cleanly before handing the same
    /// `interaction_id` over to a replacement WebSocket (Live Interactions
    /// enforces a single active client per interaction).
    async fn detach_for_handoff(&self) {
        if let LifecycleEffect::SendBestEffort(event_type) =
            self.lifecycle.apply(LifecycleEvent::BeginHandoff)
        {
            self.send_control_best_effort(event_type).await;
        }
        self.shutdown_writer().await;
    }

    /// Parses one raw text frame received during [`RealtimeSession::complete_silently`]
    /// drain, atomically buffering any usage payload alongside the resulting
    /// [`LifecycleEvent`] transition.
    fn handle_complete_drain_frame(&self, text: &str) -> Result<()> {
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            return Ok(());
        };
        let etype = value.get("event_type").and_then(Value::as_str).unwrap_or_default();
        if etype == "error" {
            let err = classify_wire_error(&value);
            let event = if matches!(err, RealtimeError::InteractionExpired) {
                LifecycleEvent::ServerExpired
            } else {
                LifecycleEvent::DrainError(err.clone())
            };
            if self.lifecycle.apply(event) == LifecycleEffect::AbortTransport {
                self.reader_cancel.cancel();
            }
            return Err(err);
        }
        let usage_ev = if matches!(
            etype,
            "interaction.completed"
                | "interaction.cancelled"
                | "interaction.canceled"
                | "interaction.status_update"
                | "usage_update"
        ) {
            let is_cumulative = etype != "usage_update";
            let usage_src = if etype == "usage_update" {
                value.get("usage").unwrap_or(&value)
            } else {
                value.get("usage").unwrap_or(&Value::Null)
            };
            parse_interactions_usage(usage_src, is_cumulative).map(|usage| ServerEvent::Usage {
                event_id: uuid::Uuid::new_v4().to_string(),
                usage,
            })
        } else {
            None
        };
        match etype {
            "interaction.completed" => {
                let _ = self.lifecycle.apply_with_events(LifecycleEvent::ServerCompleted, usage_ev);
            }
            "interaction.cancelled" | "interaction.canceled" => {
                let _ = self.lifecycle.apply_with_events(LifecycleEvent::ServerCancelled, usage_ev);
            }
            _ => {
                if let Some(ev) = usage_ev {
                    self.lifecycle.push_event(ev);
                }
            }
        }
        Ok(())
    }

    /// Processes one decoded JSON text frame inside [`Self::receive_raw`].
    ///
    /// When `complete_silently()` has transitioned `lifecycle` into
    /// `Ending { kind: Complete, .. }` or `Ended(Completed)`, routes frames
    /// through [`Self::handle_complete_drain_frame`] so in-flight
    /// `AudioDelta`/`TranscriptDelta` frames are dropped immediately while
    /// usage, errors, and terminal completion still propagate cleanly.
    ///
    /// Returns:
    /// - `Ok(Some(Some(event)))` -> deliver `event` to caller;
    /// - `Ok(Some(None))` -> clean terminal end, return `None` from `receive_raw()`;
    /// - `Ok(None)` -> frame produced no immediate output, continue reading;
    /// - `Err(err)` -> deliver protocol/expired error to caller.
    fn process_incoming_text(&self, text: &str) -> Result<Option<Option<ServerEvent>>> {
        if self.lifecycle.is_suppressing_output() {
            self.handle_complete_drain_frame(text)?;
        } else {
            let events = self.translate_raw(text)?;
            self.lifecycle.push_events(events);
        }
        match self.lifecycle.poll_lifecycle() {
            PollLifecycle::Event(event) => Ok(Some(Some(event))),
            PollLifecycle::Error(err) => Err(err),
            PollLifecycle::Closed => Ok(Some(None)),
            PollLifecycle::ReadTransport => Ok(None),
        }
    }

    async fn receive_raw(&self) -> Option<Result<ServerEvent>> {
        match self.lifecycle.poll_lifecycle() {
            PollLifecycle::Event(event) => return Some(Ok(event)),
            PollLifecycle::Error(err) => return Some(Err(err)),
            PollLifecycle::Closed => return None,
            PollLifecycle::ReadTransport => {}
        }

        let mut rx_guard = self.receiver.lock().await;
        // Recheck buffered usage and terminal state after acquiring the receiver:
        // `complete_silently()` may have drained final `Usage` and released the
        // lock while this reader was waiting.
        match self.lifecycle.poll_lifecycle() {
            PollLifecycle::Event(event) => return Some(Ok(event)),
            PollLifecycle::Error(err) => {
                *rx_guard = None;
                return Some(Err(err));
            }
            PollLifecycle::Closed => {
                *rx_guard = None;
                return None;
            }
            PollLifecycle::ReadTransport => {}
        }
        let rx = rx_guard.as_mut()?;
        loop {
            let next_msg = tokio::select! {
                biased;
                () = self.reader_cancel.cancelled() => {
                    *rx_guard = None;
                    self.lifecycle.mark_transport_closed();
                    if let Some(event) = self.lifecycle.pop_event() {
                        return Some(Ok(event));
                    }
                    return None;
                }
                msg = rx.next() => msg,
            };
            match next_msg {
                Some(Ok(Message::Text(text))) => match self.process_incoming_text(&text) {
                    Ok(Some(Some(event))) => return Some(Ok(event)),
                    Ok(Some(None)) => {
                        *rx_guard = None;
                        return None;
                    }
                    Ok(None) => {}
                    Err(err) => return Some(Err(err)),
                },
                Some(Ok(Message::Binary(bytes))) => match String::from_utf8(bytes.to_vec()) {
                    Ok(text) => match self.process_incoming_text(&text) {
                        Ok(Some(Some(event))) => return Some(Ok(event)),
                        Ok(Some(None)) => {
                            *rx_guard = None;
                            return None;
                        }
                        Ok(None) => {}
                        Err(err) => return Some(Err(err)),
                    },
                    Err(e) => {
                        return Some(Err(RealtimeError::protocol(format!(
                            "invalid UTF-8 in binary frame: {e}"
                        ))));
                    }
                },
                Some(Ok(Message::Ping(payload))) => {
                    let _ = tokio::time::timeout(
                        WRITER_ENQUEUE_TIMEOUT,
                        self.outbound_tx.send(OutboundCommand::unacked(Message::Pong(payload))),
                    )
                    .await;
                }
                Some(Ok(Message::Pong(_))) => {}
                Some(Ok(Message::Close(close_frame))) => {
                    let code = close_frame.as_ref().map(|frame| u16::from(frame.code));
                    let reason = close_frame
                        .as_ref()
                        .map(|frame| frame.reason.to_string())
                        .unwrap_or_default();
                    let expired = is_expired_message(&reason);
                    tracing::info!(
                        close_code = code.unwrap_or_default(),
                        expired,
                        "Gemini Live Interactions WebSocket closed by server"
                    );
                    *self.last_disconnect.lock() = Some(DisconnectReason { code, reason });
                    *rx_guard = None;
                    if expired {
                        let _ = self.lifecycle.apply(LifecycleEvent::ServerExpired);
                        return Some(Err(RealtimeError::InteractionExpired));
                    }
                    self.lifecycle.mark_transport_closed();
                    return None;
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    *rx_guard = None;
                    self.lifecycle.mark_transport_closed();
                    return Some(Err(RealtimeError::connection(format!("receive error: {e}"))));
                }
                None => {
                    *rx_guard = None;
                    self.lifecycle.mark_transport_closed();
                    return None;
                }
            }
        }
    }

    pub(crate) fn translate_raw(&self, raw: &str) -> Result<Vec<ServerEvent>> {
        let value: Value = serde_json::from_str(raw)
            .map_err(|e| RealtimeError::protocol(format!("invalid JSON frame: {e}")))?;
        self.translate_value(value)
    }

    fn translate_value(&self, value: Value) -> Result<Vec<ServerEvent>> {
        let Some(event_type) = value.get("event_type").and_then(Value::as_str) else {
            return Ok(Vec::new());
        };

        match event_type {
            "interaction.connected" | "interaction.created" => {
                self.connected_ack_seen.store(true, Ordering::SeqCst);
                Ok(vec![ServerEvent::SessionCreated {
                    event_id: uuid::Uuid::new_v4().to_string(),
                    session: value,
                }])
            }

            "output.audio.start" => {
                let stream_id =
                    value.get("stream_id").and_then(Value::as_str).unwrap_or_default().to_string();
                self.speech_active.store(false, Ordering::SeqCst);
                let mut state = self.stream_state.lock();
                state.active_audio_stream_id = Some(stream_id.clone());
                state.emitted_output_in_turn = true;
                state.model_turn_active = true;
                if !state.response_open {
                    state.response_open = true;
                    Ok(vec![ServerEvent::ResponseCreated {
                        event_id: uuid::Uuid::new_v4().to_string(),
                        response: json!({ "stream_id": stream_id }),
                    }])
                } else {
                    Ok(Vec::new())
                }
            }

            "output.audio.append" => {
                let Some(data_b64) = value.get("data").and_then(Value::as_str) else {
                    return Ok(Vec::new());
                };
                let delta = base64::engine::general_purpose::STANDARD
                    .decode(data_b64)
                    .map_err(|e| RealtimeError::protocol(format!("invalid audio base64: {e}")))?;
                self.speech_active.store(false, Ordering::SeqCst);
                let mut events = Vec::with_capacity(2);
                let item_id = {
                    let mut state = self.stream_state.lock();
                    let stream_id = value
                        .get("stream_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or_else(|| state.active_audio_stream_id.clone())
                        .unwrap_or_default();
                    state.emitted_output_in_turn = true;
                    state.model_turn_active = true;
                    // On warm mid-response reconnects Live Interactions omits `output.audio.start`
                    // and resumes directly with `output.audio.append`; synthesize ResponseCreated
                    // so downstream metering and playback state machines open the turn cleanly.
                    if !state.response_open {
                        state.response_open = true;
                        events.push(ServerEvent::ResponseCreated {
                            event_id: uuid::Uuid::new_v4().to_string(),
                            response: json!({
                                "stream_id": stream_id,
                                "synthesized": true
                            }),
                        });
                    }
                    stream_id
                };
                events.push(ServerEvent::AudioDelta {
                    event_id: uuid::Uuid::new_v4().to_string(),
                    response_id: String::new(),
                    item_id,
                    output_index: 0,
                    content_index: 0,
                    delta,
                });
                Ok(events)
            }

            "output.audio.stop" => {
                let pending_tool = self.call_names.lock().len() > 0;
                let item_id = {
                    let mut state = self.stream_state.lock();
                    if pending_tool {
                        state.model_turn_active = false;
                    }
                    match value.get("stream_id").and_then(Value::as_str) {
                        Some(explicit) => {
                            if state.active_audio_stream_id.as_deref() == Some(explicit) {
                                state.active_audio_stream_id = None;
                            }
                            explicit.to_owned()
                        }
                        None => state.active_audio_stream_id.take().unwrap_or_default(),
                    }
                };
                Ok(vec![ServerEvent::AudioDone {
                    event_id: uuid::Uuid::new_v4().to_string(),
                    response_id: String::new(),
                    item_id,
                    output_index: 0,
                    content_index: 0,
                }])
            }

            "output.interrupted" => {
                // Drop any abandoned pre-interruption tool calls so a subsequent turn's
                // `output.audio.stop` cannot prematurely clear `model_turn_active`.
                self.call_names.lock().clear();
                {
                    let mut state = self.stream_state.lock();
                    state.response_open = false;
                    state.emitted_output_in_turn = false;
                    state.model_turn_active = false;
                    state.active_audio_stream_id = None;
                }
                let speech_already_active = self.speech_active.swap(true, Ordering::SeqCst);
                let mut events = Vec::with_capacity(2);
                if !speech_already_active {
                    events.push(ServerEvent::SpeechStarted {
                        event_id: uuid::Uuid::new_v4().to_string(),
                        audio_start_ms: 0,
                    });
                }
                events.push(ServerEvent::ResponseCancelled {
                    event_id: uuid::Uuid::new_v4().to_string(),
                });
                Ok(events)
            }

            "output.transcript.start" => {
                if let Some(tid) = value.get("transcript_id").and_then(Value::as_str) {
                    let source =
                        value.get("source").and_then(Value::as_str).unwrap_or("model").to_string();
                    if source == "user" {
                        self.speech_active.store(true, Ordering::SeqCst);
                    }
                    self.stream_state
                        .lock()
                        .transcripts
                        .insert(tid.to_string(), TranscriptBuffer { source, text: String::new() });
                }
                Ok(Vec::new())
            }

            "output.transcript.delta" => {
                if value.get("transcription_type").and_then(Value::as_str) == Some("interim") {
                    return Ok(Vec::new());
                }
                let Some(text) =
                    value.get("text").and_then(Value::as_str).filter(|t| !t.is_empty())
                else {
                    return Ok(Vec::new());
                };
                let tid = value
                    .get("transcript_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let source = {
                    let mut state = self.stream_state.lock();
                    let entry = state.transcripts.entry(tid.clone()).or_insert_with(|| {
                        let inferred = value
                            .get("source")
                            .and_then(Value::as_str)
                            .unwrap_or("model")
                            .to_string();
                        TranscriptBuffer { source: inferred, text: String::new() }
                    });
                    entry.text.push_str(text);
                    let src = entry.source.clone();
                    if src != "user" {
                        state.emitted_output_in_turn = true;
                        state.model_turn_active = true;
                    }
                    src
                };
                if source == "user" {
                    Ok(vec![ServerEvent::InputTranscriptDelta {
                        item_id: tid,
                        content_index: 0,
                        delta: text.to_string(),
                    }])
                } else {
                    Ok(vec![ServerEvent::TranscriptDelta {
                        event_id: uuid::Uuid::new_v4().to_string(),
                        response_id: String::new(),
                        item_id: tid,
                        output_index: 0,
                        content_index: 0,
                        delta: text.to_string(),
                    }])
                }
            }

            "output.transcript.stop" => {
                let tid = value
                    .get("transcript_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let (removed, still_user_speaking) = {
                    let mut state = self.stream_state.lock();
                    let removed = state.transcripts.remove(&tid);
                    (removed, state.has_open_user_transcript())
                };
                let Some(entry) = removed else {
                    return Ok(Vec::new());
                };
                if entry.source == "user" {
                    if !still_user_speaking {
                        self.speech_active.store(false, Ordering::SeqCst);
                    }
                    if entry.text.is_empty() {
                        Ok(Vec::new())
                    } else {
                        Ok(vec![ServerEvent::InputTranscriptCompleted {
                            item_id: tid,
                            content_index: 0,
                            transcript: entry.text,
                        }])
                    }
                } else if entry.text.is_empty() {
                    Ok(Vec::new())
                } else {
                    Ok(vec![ServerEvent::TranscriptDone {
                        event_id: uuid::Uuid::new_v4().to_string(),
                        response_id: String::new(),
                        item_id: tid,
                        output_index: 0,
                        content_index: 0,
                        transcript: entry.text,
                    }])
                }
            }

            "function_call" => {
                let call_id = value
                    .get("call_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        RealtimeError::protocol("function_call frame missing non-empty call_id")
                    })?
                    .to_string();
                let name = value
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        RealtimeError::protocol("function_call frame missing non-empty name")
                    })?
                    .to_string();
                let arguments = match value.get("arguments") {
                    Some(Value::Null) | None => json!({}),
                    Some(v) => v.clone(),
                };
                self.call_names.lock().insert(call_id.clone(), name.clone());
                {
                    let mut state = self.stream_state.lock();
                    state.emitted_output_in_turn = true;
                    if state.active_audio_stream_id.is_none() {
                        state.model_turn_active = false;
                    }
                }
                Ok(vec![ServerEvent::FunctionCallDone {
                    event_id: uuid::Uuid::new_v4().to_string(),
                    response_id: String::new(),
                    item_id: call_id.clone(),
                    output_index: 0,
                    call_id,
                    name,
                    arguments,
                }])
            }

            "interaction.status_update" => {
                let raw_status = value.get("status").and_then(Value::as_str).unwrap_or_default();
                let mut events = Vec::new();
                match raw_status {
                    "in_progress" => {
                        self.stream_state.lock().model_turn_active = true;
                        events.push(ServerEvent::InteractionStatus {
                            event_id: uuid::Uuid::new_v4().to_string(),
                            status: InteractionStatus::InProgress,
                        });
                    }
                    "requires_action" => {
                        let mut state = self.stream_state.lock();
                        if state.active_audio_stream_id.is_none() {
                            state.model_turn_active = false;
                        }
                        drop(state);
                        events.push(ServerEvent::InteractionStatus {
                            event_id: uuid::Uuid::new_v4().to_string(),
                            status: InteractionStatus::InProgress,
                        });
                    }
                    "idle" => {
                        let close_turn = {
                            let mut state = self.stream_state.lock();
                            if !state.has_open_user_transcript() {
                                self.speech_active.store(false, Ordering::SeqCst);
                            }
                            let had_output = state.response_open || state.emitted_output_in_turn;
                            state.response_open = false;
                            state.emitted_output_in_turn = false;
                            state.model_turn_active = false;
                            state.active_audio_stream_id = None;
                            had_output
                        };
                        if close_turn {
                            events.push(ServerEvent::GenerationComplete {
                                event_id: uuid::Uuid::new_v4().to_string(),
                            });
                            events.push(ServerEvent::ResponseDone {
                                event_id: uuid::Uuid::new_v4().to_string(),
                                response: json!({ "usageDeferred": true }),
                            });
                        }
                        events.push(ServerEvent::InteractionStatus {
                            event_id: uuid::Uuid::new_v4().to_string(),
                            status: InteractionStatus::Idle,
                        });
                        events.push(ServerEvent::ModelWaitingForInput {
                            event_id: uuid::Uuid::new_v4().to_string(),
                        });
                    }
                    "completed" | "cancelled" | "canceled" | "failed" => {
                        self.speech_active.store(false, Ordering::SeqCst);
                        self.stream_state.lock().model_turn_active = false;
                        events.push(ServerEvent::InteractionStatus {
                            event_id: uuid::Uuid::new_v4().to_string(),
                            status: InteractionStatus::Idle,
                        });
                    }
                    _ => {
                        events.push(ServerEvent::InteractionStatus {
                            event_id: uuid::Uuid::new_v4().to_string(),
                            status: InteractionStatus::Unknown,
                        });
                    }
                }
                // Live Interactions `gemini-live-1` currently delivers session-cumulative usage
                // inside `interaction.status_update` (empirical finding #4209 Q5).
                if let Some(usage_val) = value.get("usage")
                    && let Some(usage) = parse_interactions_usage(usage_val, true)
                {
                    events.push(ServerEvent::Usage {
                        event_id: uuid::Uuid::new_v4().to_string(),
                        usage,
                    });
                }
                Ok(events)
            }

            "usage_update" => {
                let usage_val = value.get("usage").unwrap_or(&value);
                if let Some(usage) = parse_interactions_usage(usage_val, false) {
                    Ok(vec![ServerEvent::Usage {
                        event_id: uuid::Uuid::new_v4().to_string(),
                        usage,
                    }])
                } else {
                    Ok(Vec::new())
                }
            }

            "interaction.requires_reconnection" => {
                let time_left = value
                    .get("time_left")
                    .or_else(|| value.get("timeLeft"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(ref tl) = time_left
                    && let Some(dur) = parse_duration_string(tl)
                {
                    let _ = self.replacement_deadline_tx.send(Some(Instant::now() + dur));
                }
                tracing::info!(
                    time_left = ?time_left,
                    "Gemini Live Interactions requested planned reconnection"
                );
                Ok(vec![ServerEvent::PlannedRotation { time_left }])
            }

            "interaction.completed" | "interaction.cancelled" | "interaction.canceled" => {
                let event = if event_type == "interaction.completed" {
                    LifecycleEvent::ServerCompleted
                } else {
                    LifecycleEvent::ServerCancelled
                };
                let mut events = Vec::new();
                if let Some(usage_val) = value.get("usage")
                    && let Some(usage) = parse_interactions_usage(usage_val, true)
                {
                    events.push(ServerEvent::Usage {
                        event_id: uuid::Uuid::new_v4().to_string(),
                        usage,
                    });
                }
                let _ = self.lifecycle.apply(event);
                Ok(events)
            }

            "error" => {
                let err = classify_wire_error(&value);
                if matches!(err, RealtimeError::InteractionExpired) {
                    let _ = self.lifecycle.apply(LifecycleEvent::ServerExpired);
                    return Err(err);
                }
                let error_obj = value.get("error").unwrap_or(&value);
                let code =
                    error_obj.get("code").and_then(Value::as_str).unwrap_or("unknown").to_string();
                let message = error_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("provider error")
                    .to_string();
                Ok(vec![ServerEvent::Error {
                    event_id: uuid::Uuid::new_v4().to_string(),
                    error: ErrorInfo {
                        error_type: code.clone(),
                        code: Some(code),
                        message,
                        param: None,
                    },
                }])
            }

            // Forward-compatibility rule: silently ignore `step.*` and unknown future events.
            _ => Ok(Vec::new()),
        }
    }
}

#[async_trait]
impl RealtimeRecovery for GeminiInteractionsSession {
    fn classify(&self, cause: &RecoveryCause) -> RecoveryDisposition {
        if !self.lifecycle.is_recovery_eligible() {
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
                if !self.connected_ack_seen.load(Ordering::SeqCst)
                    && self.last_disconnect.lock().is_some() =>
            {
                RecoveryDisposition::Fatal
            }
            RecoveryCause::UnexpectedEof | RecoveryCause::PlannedRotation { .. } => {
                RecoveryDisposition::Recoverable
            }
        }
    }

    fn classify_attempt_error(&self, error: &RealtimeError) -> RecoveryDisposition {
        match error {
            RealtimeError::InteractionExpired
            | RealtimeError::AuthError(_)
            | RealtimeError::ConfigError(_) => RecoveryDisposition::Fatal,
            RealtimeError::ConnectionError(_) | RealtimeError::Timeout(_) => {
                RecoveryDisposition::Recoverable
            }
            other if other.is_connection_reset() => RecoveryDisposition::Recoverable,
            _ => RecoveryDisposition::Fatal,
        }
    }

    fn requires_detach_before_attach(&self) -> bool {
        true
    }

    async fn recover(&self, context: RecoveryContext<'_>) -> Result<RecoveredSession> {
        if self.lifecycle.is_expired() {
            return Err(RealtimeError::InteractionExpired);
        }

        // Live Interactions allows only one attached client per `interaction.id`.
        // Detach the current transport first (without cancelling server state) so
        // the replacement WebSocket can attach cleanly and subsequent `old.close()`
        // does not emit `interaction.cancel`.
        self.detach_for_handoff().await;

        let config = context.config().clone();
        match Self::attach_with_deadline(
            self.backend.clone(),
            &self.model_id,
            self.interaction_id.clone(),
            config,
            context.deadline(),
            false,
        )
        .await
        {
            Ok(mut candidate) => {
                candidate.complete_drain_timeout = self.complete_drain_timeout;
                let recovered: Arc<dyn RealtimeSession> = Arc::new(candidate);
                Ok(RecoveredSession::new(recovered, RecoveryContinuity::Resumed))
            }
            Err(RealtimeError::InteractionExpired) => {
                let _ = self.lifecycle.apply(LifecycleEvent::ServerExpired);
                Err(RealtimeError::InteractionExpired)
            }
            Err(err) => Err(err),
        }
    }
}

impl RealtimeLifecycle for GeminiInteractionsSession {
    fn subscribe_replacement_deadline(&self) -> watch::Receiver<Option<Instant>> {
        self.replacement_deadline_rx.clone()
    }
}

#[async_trait]
impl RealtimeSession for GeminiInteractionsSession {
    fn session_id(&self) -> &str {
        &self.interaction_id
    }

    fn is_connected(&self) -> bool {
        self.lifecycle.is_connected()
    }

    fn is_quiescent(&self) -> bool {
        self.is_turn_idle()
    }

    fn recovery(&self) -> Option<&dyn RealtimeRecovery> {
        Some(self)
    }

    fn lifecycle(&self) -> Option<&dyn RealtimeLifecycle> {
        Some(self)
    }

    fn disconnect_reason(&self) -> Option<DisconnectReason> {
        self.last_disconnect.lock().clone()
    }

    #[cfg(any(test, feature = "recovery-test-utils"))]
    async fn force_transport_break(&self) -> Result<()> {
        self.lifecycle.mark_transport_closed();
        self.cancel_token.lock().await.cancel();
        if let Some(handle) = self.writer_task.lock().await.take() {
            handle.abort();
        }
        Ok(())
    }

    async fn send_audio(&self, audio: &AudioChunk) -> Result<()> {
        let b64 = match (audio.format.encoding, audio.format.sample_rate, audio.format.channels) {
            (AudioEncoding::Pcm16, 16000, 1) => {
                base64::engine::general_purpose::STANDARD.encode(&audio.data)
            }
            (AudioEncoding::Pcm16, 8000, 1) => {
                if !audio.data.len().is_multiple_of(2) {
                    return Err(RealtimeError::audio(format!(
                        "8kHz PCM16 chunk must have even byte length, got {}",
                        audio.data.len()
                    )));
                }
                // `audio_config.input_stream` is pinned to `audio/pcm;rate=16000`, so
                // upsample 8 kHz mono PCM16 to 16 kHz by duplicating each 16-bit sample.
                let mut pcm16_16k = Vec::with_capacity(audio.data.len() * 2);
                for sample in audio.data.as_chunks::<2>().0 {
                    pcm16_16k.extend_from_slice(sample);
                    pcm16_16k.extend_from_slice(sample);
                }
                base64::engine::general_purpose::STANDARD.encode(&pcm16_16k)
            }
            (AudioEncoding::G711Ulaw, 8000, 1) => {
                let samples_8k = crate::audio::g711::decode_ulaw_frame(&audio.data);
                let mut pcm16_16k = Vec::with_capacity(samples_8k.len() * 4);
                for &sample in &samples_8k {
                    let le = sample.to_le_bytes();
                    pcm16_16k.extend_from_slice(&le);
                    pcm16_16k.extend_from_slice(&le);
                }
                base64::engine::general_purpose::STANDARD.encode(&pcm16_16k)
            }
            _ => {
                return Err(RealtimeError::audio(format!(
                    "Live Interactions supports mono PCM16 (16kHz/8kHz) or 8kHz G.711 u-law, got {:?}",
                    audio.format
                )));
            }
        };
        self.send_audio_base64(&b64).await
    }

    async fn send_audio_base64(&self, audio_base64: &str) -> Result<()> {
        self.send_json(&json!({
            "event_type": "input.audio.append",
            "data": audio_base64,
        }))
        .await
    }

    async fn send_text(&self, text: &str) -> Result<()> {
        self.send_json(&json!({
            "event_type": "input",
            "content": [{ "type": "text", "text": text }],
        }))
        .await
    }

    async fn send_video_frame(&self, mime_type: &str, data_base64: &str) -> Result<()> {
        self.send_json(&json!({
            "event_type": "input.video.append",
            "mime_type": mime_type,
            "data": data_base64,
        }))
        .await
    }

    async fn send_tool_response(&self, response: ToolResponse) -> Result<()> {
        let name = self.call_names.lock().remove(&response.call_id).unwrap_or_default();
        // Live Interactions rejects `function_result.scheduling` with WS 1007; omit it.
        self.send_json(&json!({
            "event_type": "function_result",
            "call_id": response.call_id,
            "name": name,
            "is_error": false,
            "result": response.output,
        }))
        .await?;
        self.stream_state.lock().model_turn_active = true;
        Ok(())
    }

    async fn begin_activity(&self) -> Result<()> {
        if !self.vad_manual {
            return Ok(());
        }
        if !self.activity_open.swap(true, Ordering::SeqCst) {
            self.send_json(&json!({ "event_type": "input.audio.activity_start" })).await?;
        }
        Ok(())
    }

    async fn commit_audio(&self) -> Result<()> {
        if self.vad_manual {
            if self.activity_open.swap(false, Ordering::SeqCst) {
                self.send_json(&json!({ "event_type": "input.audio.activity_end" })).await?;
            }
        } else {
            self.send_json(&json!({ "event_type": "input.audio.stop" })).await?;
        }
        Ok(())
    }

    async fn clear_audio(&self) -> Result<()> {
        Ok(())
    }

    async fn create_response(&self) -> Result<()> {
        Ok(())
    }

    async fn interrupt(&self) -> Result<()> {
        // Match `GeminiLiveSession::interrupt()` parity: clear any locally
        // buffered input first, never send call-destroying `interaction.cancel`
        // under automatic server VAD, and return `Ok(())` because
        // `RealtimeRunner::invoke_write()` escalates any raw `Err` into a fatal
        // `RecoveryCause::WriteFailed`.
        self.clear_audio().await?;
        if self.vad_manual {
            self.begin_activity().await?;
        } else {
            tracing::debug!("interrupt() is a no-op under Live Interactions automatic server VAD");
        }
        Ok(())
    }

    async fn send_event(&self, event: ClientEvent) -> Result<()> {
        match event {
            ClientEvent::Message { role, parts } => {
                if role != "user" {
                    return Err(RealtimeError::config(format!(
                        "Live Interactions mid-session input only accepts role 'user', got '{role}'"
                    )));
                }
                let content = translate_user_parts(&parts)?;
                self.send_json(&json!({
                    "event_type": "input",
                    "content": content,
                }))
                .await
            }
            ClientEvent::ResponseCancel if self.vad_manual => self.interrupt().await,
            ClientEvent::ResponseCancel => {
                tracing::warn!(
                    "ignoring ClientEvent::ResponseCancel under Live Interactions automatic server VAD"
                );
                Ok(())
            }
            ClientEvent::UpdateSession { .. } => {
                Err(RealtimeError::ProviderError("Internal intent leaked to transport".to_string()))
            }
            ClientEvent::AudioDelta { .. }
            | ClientEvent::InputAudioBufferCommit
            | ClientEvent::InputAudioBufferClear
            | ClientEvent::ConversationItemCreate { .. }
            | ClientEvent::ResponseCreate { .. }
            | ClientEvent::SessionUpdate { .. } => {
                tracing::debug!(
                    "ignoring unsupported OpenAI-specific ClientEvent on Live Interactions"
                );
                Ok(())
            }
        }
    }

    async fn next_event(&self) -> Option<Result<ServerEvent>> {
        self.receive_raw().await
    }

    fn events(&self) -> Pin<Box<dyn Stream<Item = Result<ServerEvent>> + Send + '_>> {
        Box::pin(async_stream::stream! {
            loop {
                match self.receive_raw().await {
                    Some(Ok(event)) => yield Ok(event),
                    Some(Err(err)) => yield Err(err),
                    None => break,
                }
            }
        })
    }

    async fn complete_silently(&self) -> Result<bool> {
        match self.lifecycle.apply(LifecycleEvent::BeginEnd(PendingEnd::Complete)) {
            LifecycleEffect::Proceed => {}
            LifecycleEffect::AlreadyDone => return Ok(true),
            _ => return Ok(false),
        }

        let mut guard = LifecycleSendGuard::new(self);

        // Empirical finding #4209 Q3: under `minimal` / omitted thinking,
        // `interaction.complete` closes with 0 B trailing audio and flushes final
        // usage on `interaction.completed`. Under `low`/`medium`/`high`,
        // `interaction.complete` lets background reasoning speak 5-7 s of wrap-up,
        // whereas `interaction.cancel` stops immediately with 0 B audio and still
        // returns final usage on `interaction.cancelled`.
        let wire_event =
            if self.thinking_active { "interaction.cancel" } else { "interaction.complete" };
        match self.send_confirmed_control_frame(&guard, wire_event).await {
            Ok(()) => {
                let _ = self.lifecycle.apply(LifecycleEvent::WriterFlushed);
            }
            Err(err) => {
                let _ = self.lifecycle.apply(LifecycleEvent::WriterFailed);
                guard.disarm();
                self.shutdown_writer().await;
                return Err(err);
            }
        }

        // Once the writer has flushed the terminal control frame, wait until
        // the lifecycle cell reaches `Ended(_)` or `transport_open == false`
        // (either via the active `receive_raw()` reader or by draining directly
        // if no reader holds `self.receiver`).
        let deadline = tokio::time::Instant::now() + self.complete_drain_timeout;

        loop {
            let notified = self.lifecycle.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.lifecycle.is_drain_done() {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                tracing::debug!(
                    "timed out awaiting terminal usage ack during complete_silently; closing transport"
                );
                break;
            }

            let lock_step = tokio::time::timeout_at(deadline, async {
                tokio::select! {
                    biased;
                    () = &mut notified => None,
                    rx_guard = self.receiver.lock() => Some(rx_guard),
                }
            })
            .await;

            match lock_step {
                Ok(None) => continue,
                Err(_) => {
                    tracing::debug!(
                        "timed out waiting for active reader during complete_silently drain; closing transport"
                    );
                    break;
                }
                Ok(Some(mut rx_guard)) => {
                    let Some(rx) = rx_guard.as_mut() else {
                        break;
                    };
                    while !self.lifecycle.is_drain_done() {
                        let next_msg = tokio::time::timeout_at(deadline, async {
                            tokio::select! {
                                biased;
                                () = self.reader_cancel.cancelled() => None,
                                msg = rx.next() => Some(msg),
                            }
                        })
                        .await;
                        match next_msg {
                            Ok(None) => {
                                *rx_guard = None;
                                break;
                            }
                            Ok(Some(Some(Ok(Message::Text(text))))) => {
                                if self.handle_complete_drain_frame(&text).is_err() {
                                    break;
                                }
                            }
                            Ok(Some(Some(Ok(Message::Binary(bytes))))) => {
                                if let Ok(text) = String::from_utf8(bytes.to_vec())
                                    && self.handle_complete_drain_frame(&text).is_err()
                                {
                                    break;
                                }
                            }
                            Ok(Some(Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))))) => {}
                            Ok(Some(Some(Ok(Message::Close(close_frame))))) => {
                                let code = close_frame.as_ref().map(|f| u16::from(f.code));
                                let reason = close_frame
                                    .as_ref()
                                    .map(|f| f.reason.to_string())
                                    .unwrap_or_default();
                                *self.last_disconnect.lock() =
                                    Some(DisconnectReason { code, reason: reason.clone() });
                                *rx_guard = None;
                                if is_expired_message(&reason) {
                                    let _ = self.lifecycle.apply(LifecycleEvent::ServerExpired);
                                } else {
                                    self.lifecycle.mark_transport_closed();
                                }
                                break;
                            }
                            Ok(Some(Some(Err(_)) | None)) => {
                                *rx_guard = None;
                                self.lifecycle.mark_transport_closed();
                                break;
                            }
                            Err(_) => break,
                            Ok(Some(Some(Ok(_)))) => {}
                        }
                    }
                    break;
                }
            }
        }

        let _ = self.lifecycle.apply(LifecycleEvent::DrainTimedOut);
        let outcome = self.lifecycle.complete_outcome();
        guard.disarm();
        self.shutdown_writer().await;
        outcome
    }

    async fn suspend_detached(&self) -> Result<bool> {
        match self.lifecycle.apply(LifecycleEvent::BeginEnd(PendingEnd::Detach)) {
            LifecycleEffect::Proceed => {}
            LifecycleEffect::AlreadyDone => return Ok(true),
            _ => return Ok(false),
        }

        let mut guard = LifecycleSendGuard::new(self);
        match self.send_confirmed_control_frame(&guard, "interaction.disconnect").await {
            Ok(()) => {
                let _ = self.lifecycle.apply(LifecycleEvent::WriterFlushed);
            }
            Err(err) => {
                let _ = self.lifecycle.apply(LifecycleEvent::WriterFailed);
                guard.disarm();
                self.shutdown_writer().await;
                return Err(err);
            }
        }
        let outcome = self.lifecycle.detach_outcome();
        guard.disarm();
        self.shutdown_writer().await;
        outcome
    }

    fn is_gracefully_ended(&self) -> bool {
        self.lifecycle.is_gracefully_ended()
    }

    async fn close(&self) -> Result<()> {
        match self.lifecycle.apply(LifecycleEvent::CloseRequested) {
            LifecycleEffect::SendBestEffort(event_type) => {
                self.send_control_best_effort(event_type).await;
            }
            LifecycleEffect::AbortTransport => {
                self.reader_cancel.cancel();
            }
            _ => {}
        }
        self.shutdown_writer().await;
        Ok(())
    }

    async fn mutate_context(&self, config: RealtimeConfig) -> Result<ContextMutationOutcome> {
        if !self.is_turn_idle() {
            return Err(RealtimeError::NotQuiescent);
        }

        let active = self.active_config.lock().clone();
        // Only `instruction` and `tools` are mutable mid-session via `interaction.update`.
        let mut candidate_cmp = config.clone();
        let active_cmp = active.clone();
        candidate_cmp.instruction = active_cmp.instruction.clone();
        candidate_cmp.tools = active_cmp.tools.clone();
        if candidate_cmp != active_cmp
            || (config.instruction.is_none() && active.instruction.is_some())
        {
            return Ok(ContextMutationOutcome::RequiresResumption(Box::new(config)));
        }

        let mut update = Map::new();
        update.insert("event_type".to_string(), Value::String("interaction.update".to_string()));

        let instruction_changed = active.instruction != config.instruction;
        if instruction_changed && let Some(text) = &config.instruction {
            update.insert("system_instruction".to_string(), Value::String(text.clone()));
        }

        let tools_empty =
            |tools: &Option<Vec<ToolDefinition>>| tools.as_ref().is_none_or(Vec::is_empty);
        let tools_changed = !(tools_empty(&active.tools) && tools_empty(&config.tools))
            && active.tools != config.tools;
        if tools_changed {
            let compiled = compile_interactions_tools(config.tools.as_deref())?;
            update.insert("tools".to_string(), Value::Array(compiled));
        }

        if !instruction_changed && !tools_changed {
            *self.active_config.lock() = config;
            return Ok(ContextMutationOutcome::Applied);
        }

        tracing::info!(
            instruction_bytes = config.instruction.as_ref().map_or(0, String::len),
            instruction_changed,
            tools_changed,
            "sending Gemini Live Interactions interaction.update"
        );
        self.send_json(&Value::Object(update)).await?;
        *self.active_config.lock() = config;
        Ok(ContextMutationOutcome::Applied)
    }
}

fn drain_pending_acks(outbound_rx: &mut mpsc::Receiver<OutboundCommand>, reason: &str) {
    while let Ok(pending) = outbound_rx.try_recv() {
        if let Some(ack) = pending.ack {
            let _ = ack.send(Err(RealtimeError::connection(reason)));
        }
    }
}

fn spawn_writer_task(
    mut sink: WsSink,
    mut outbound_rx: mpsc::Receiver<OutboundCommand>,
    cancel_token: CancellationToken,
    lifecycle: Arc<LifecycleCell>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel_token.cancelled() => {
                    drain_pending_acks(&mut outbound_rx, "WebSocket writer cancelled before send");
                    break;
                }
                cmd = outbound_rx.recv() => {
                    match cmd {
                        Some(cmd) => {
                            let should_close = matches!(cmd.message, Message::Close(_));
                            match sink.send(cmd.message).await {
                                Ok(()) => {
                                    if let Some(ack) = cmd.ack {
                                        let _ = ack.send(Ok(()));
                                    }
                                    if should_close {
                                        break;
                                    }
                                }
                                Err(error) => {
                                    lifecycle.mark_transport_closed();
                                    tracing::warn!(
                                        error = %error,
                                        "Gemini Live Interactions WebSocket writer send failed"
                                    );
                                    if let Some(ack) = cmd.ack {
                                        let _ = ack.send(Err(RealtimeError::connection(
                                            "WebSocket writer send failed",
                                        )));
                                    }
                                    drain_pending_acks(
                                        &mut outbound_rx,
                                        "WebSocket writer terminated before send",
                                    );
                                    break;
                                }
                            }
                        }
                        None => break,
                    }
                }
            }
        }
        lifecycle.mark_transport_closed();
    })
}

fn validate_config(config: &RealtimeConfig) -> Result<()> {
    if config.affective_dialog == Some(true) {
        return Err(RealtimeError::config(
            "Live Interactions does not support affective_dialog; omit affective_dialog or set it to false",
        ));
    }
    if let Some(level) = extract_thinking_level(config)? {
        let _ = level;
    }
    if let Some(vad) = &config.turn_detection
        && vad.mode == VadMode::None
        && (vad.start_of_speech_sensitivity.is_some()
            || vad.end_of_speech_sensitivity.is_some()
            || vad.prefix_padding_ms.is_some()
            || vad.silence_duration_ms.is_some())
    {
        return Err(RealtimeError::config(
            "manual VAD (VadMode::None) cannot be combined with automatic VAD tuning fields",
        ));
    }
    Ok(())
}

fn extract_thinking_level(config: &RealtimeConfig) -> Result<Option<String>> {
    let Some(extra) = &config.extra else {
        return Ok(None);
    };
    let Some(raw) = extra.get("thinking_level") else {
        return Ok(None);
    };
    let Some(text) = raw.as_str() else {
        return Err(RealtimeError::config("extra.thinking_level must be a string"));
    };
    let lower = text.trim().to_ascii_lowercase();
    match lower.as_str() {
        "minimal" | "low" | "medium" | "high" => Ok(Some(lower)),
        other => Err(RealtimeError::config(format!(
            "unsupported thinking_level '{other}'; expected minimal, low, medium, or high"
        ))),
    }
}

fn is_thinking_active(config: &RealtimeConfig) -> bool {
    matches!(
        extract_thinking_level(config).ok().flatten().as_deref(),
        Some("low" | "medium" | "high")
    )
}

fn compile_interactions_tools(tools: Option<&[ToolDefinition]>) -> Result<Vec<Value>> {
    let Some(defs) = tools else {
        return Ok(Vec::new());
    };
    if defs.is_empty() {
        return Ok(Vec::new());
    }
    let cache = SchemaCache::new();
    let adapter = GeminiSchemaAdapter::json_schema();
    let mut compiled = Vec::with_capacity(defs.len());
    for def in defs {
        adapter
            .validate_tool_name(&def.name)
            .map_err(|e| RealtimeError::config(format!("invalid tool name '{}': {e}", def.name)))?;
        let mut entry = Map::new();
        entry.insert("type".to_string(), Value::String("function".to_string()));
        entry.insert("name".to_string(), Value::String(def.name.clone()));
        if let Some(desc) = &def.description {
            entry.insert("description".to_string(), Value::String(desc.clone()));
        }
        let compiled_schema = match &def.parameters {
            Some(raw_schema) => cache.get_or_compile(raw_schema, &adapter).map_err(|e| {
                RealtimeError::config(format!(
                    "failed to compile Draft 2020-12 schema for tool '{}': {e}",
                    def.name
                ))
            })?,
            None => adapter.empty_schema(),
        };
        entry.insert("parameters".to_string(), compiled_schema);
        // Live Interactions rejects `tools[].behavior` with HTTP 400; intentionally omitted.
        compiled.push(Value::Object(entry));
    }
    Ok(compiled)
}

/// Construct the JSON request body for `POST /v1beta/interactions`.
pub(crate) fn build_create_request(model: &str, config: &RealtimeConfig) -> Result<Value> {
    validate_config(config)?;

    let mut body = Map::new();
    body.insert("model".to_string(), Value::String(normalize_model_id(model)));
    let store = config
        .extra
        .as_ref()
        .and_then(|e| e.get("store"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    body.insert("store".to_string(), Value::Bool(store));

    if let Some(instruction) = &config.instruction {
        body.insert("system_instruction".to_string(), Value::String(instruction.clone()));
    }

    // Create-time silent history seeding (`input` + `input_mode: "silent"`).
    if let Some(extra) = &config.extra
        && let Some(input) = extra.get("input")
    {
        body.insert("input".to_string(), input.clone());
        let mode = extra.get("input_mode").and_then(Value::as_str).unwrap_or("silent");
        body.insert("input_mode".to_string(), Value::String(mode.to_string()));
    }

    let compiled_tools = compile_interactions_tools(config.tools.as_deref())?;
    if !compiled_tools.is_empty() {
        body.insert("tools".to_string(), Value::Array(compiled_tools));
    }

    let mut gen_cfg = Map::new();
    if let Some(temp) = config.temperature {
        gen_cfg.insert("temperature".to_string(), json!(temp));
    }
    if let Some(max_tokens) = config.max_response_output_tokens {
        gen_cfg.insert("max_output_tokens".to_string(), json!(max_tokens));
    }
    if let Some(thinking_level) = extract_thinking_level(config)? {
        gen_cfg.insert("thinking_level".to_string(), Value::String(thinking_level));
    }

    // Speech config MUST be a 1-element array (`[{"voice": ..., "language": ...}]`);
    // flat object forms are rejected with HTTP 400 on live Studio (`#4209` Q2).
    let language = config.language.as_ref().map(|l| l.as_str().to_string()).or_else(|| {
        config
            .extra
            .as_ref()
            .and_then(|e| e.get("language_code"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    if config.voice.is_some() || language.is_some() {
        let mut speech_entry = Map::new();
        if let Some(voice) = &config.voice {
            speech_entry.insert("voice".to_string(), Value::String(voice.clone()));
        }
        if let Some(lang) = language {
            speech_entry.insert("language".to_string(), Value::String(lang));
        }
        gen_cfg
            .insert("speech_config".to_string(), Value::Array(vec![Value::Object(speech_entry)]));
    }

    // Audio stream and VAD configuration (`activity_handling` omitted per `#4209` Q2).
    let mut audio_cfg = Map::new();
    audio_cfg.insert("input_stream".to_string(), Value::String("audio/pcm;rate=16000".to_string()));
    if let Some(vad) = &config.turn_detection {
        match vad.mode {
            VadMode::None => {
                audio_cfg.insert("vad_mode".to_string(), Value::String("manual".to_string()));
            }
            VadMode::ServerVad | VadMode::SemanticVad => {
                audio_cfg.insert("vad_mode".to_string(), Value::String("auto".to_string()));
                if let Some(start) = vad.start_of_speech_sensitivity {
                    let s = match start {
                        StartOfSpeechSensitivity::High => "high",
                        StartOfSpeechSensitivity::Low => "low",
                    };
                    audio_cfg.insert(
                        "start_of_speech_sensitivity".to_string(),
                        Value::String(s.to_string()),
                    );
                }
                if let Some(end) = vad.end_of_speech_sensitivity {
                    let s = match end {
                        EndOfSpeechSensitivity::High => "high",
                        EndOfSpeechSensitivity::Low => "low",
                    };
                    audio_cfg.insert(
                        "end_of_speech_sensitivity".to_string(),
                        Value::String(s.to_string()),
                    );
                }
                if let Some(prefix_ms) = vad.prefix_padding_ms {
                    audio_cfg.insert("prefix_padding_ms".to_string(), json!(prefix_ms));
                }
                if let Some(silence_ms) = vad.silence_duration_ms {
                    audio_cfg.insert("silence_duration_ms".to_string(), json!(silence_ms));
                }
            }
        }
    } else {
        audio_cfg.insert("vad_mode".to_string(), Value::String("auto".to_string()));
    }
    gen_cfg.insert("audio_config".to_string(), Value::Object(audio_cfg));

    // Bilingual input transcription language pinning & custom vocabulary live in
    // `generation_config.transcription_config` (`#4209` Q2).
    if let Some(tc) = &config.input_audio_transcription {
        let mut tc_obj = Map::new();
        if !tc.language_codes.is_empty() {
            tc_obj.insert(
                "language_codes".to_string(),
                Value::Array(
                    tc.language_codes
                        .iter()
                        .map(|code| Value::String(code.as_str().to_string()))
                        .collect(),
                ),
            );
        }
        if let Some(vocab) = &tc.custom_vocabulary
            && !vocab.is_empty()
        {
            tc_obj.insert(
                "custom_vocabulary".to_string(),
                Value::Array(vocab.iter().cloned().map(Value::String).collect()),
            );
        }
        gen_cfg.insert("transcription_config".to_string(), Value::Object(tc_obj));
    }

    if !gen_cfg.is_empty() {
        body.insert("generation_config".to_string(), Value::Object(gen_cfg));
    }

    Ok(Value::Object(body))
}

fn interactions_http_client(bypass_proxy: bool) -> Result<&'static reqwest::Client> {
    static DIRECT_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    static PROXIED_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    let slot = if bypass_proxy { &DIRECT_CLIENT } else { &PROXIED_CLIENT };
    if let Some(client) = slot.get() {
        return Ok(client);
    }
    let mut builder = reqwest::Client::builder()
        .timeout(HANDSHAKE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none());
    if bypass_proxy {
        builder = builder.no_proxy();
    }
    let built = builder
        .build()
        .map_err(|e| RealtimeError::connection(format!("failed to build HTTP client: {e}")))?;
    let _ = slot.set(built);
    Ok(slot.get().expect("interactions_http_client initialized"))
}

async fn create_interaction(backend: &GeminiInteractionsBackend, body: &Value) -> Result<String> {
    let url = backend.interactions_create_url();
    let is_loopback = url::Url::parse(&url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .is_some_and(|host| matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]"));

    let client = interactions_http_client(is_loopback)?;

    let mut req = client.post(&url).json(body);
    let api_key = backend.api_key();
    if !api_key.is_empty() {
        req = req.header("x-goog-api-key", api_key);
    }

    let response = req
        .send()
        .await
        .map_err(|e| RealtimeError::connection(format!("POST /interactions failed: {e}")))?;
    let status = response.status();
    let response_text = response.text().await.unwrap_or_default();

    if !status.is_success() {
        let parsed_err = serde_json::from_str::<Value>(&response_text).ok();
        let err_code = parsed_err
            .as_ref()
            .and_then(|v| v.get("error"))
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let err_msg = parsed_err
            .as_ref()
            .and_then(|v| v.get("error"))
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("request failed");
        return Err(match status.as_u16() {
            401 | 403 => {
                RealtimeError::AuthError(format!("Live Interactions auth rejected (HTTP {status})"))
            }
            400 => RealtimeError::config(format!(
                "Live Interactions create rejected (HTTP 400 {err_code}): {err_msg}"
            )),
            404 => RealtimeError::InteractionExpired,
            code => RealtimeError::server(code.to_string(), err_msg.to_string()),
        });
    }

    let parsed: Value = serde_json::from_str(&response_text)
        .map_err(|e| RealtimeError::protocol(format!("invalid create interaction JSON: {e}")))?;
    let id =
        parsed.get("id").and_then(Value::as_str).filter(|id| !id.trim().is_empty()).ok_or_else(
            || RealtimeError::protocol("POST /interactions response missing non-empty 'id'"),
        )?;
    Ok(id.to_string())
}

fn translate_user_parts(parts: &[adk_core::types::Part]) -> Result<Value> {
    let mut items = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            adk_core::types::Part::Text { text } => {
                items.push(json!({ "type": "text", "text": text }));
            }
            adk_core::types::Part::InlineData { mime_type, data, .. } => {
                let b64 = base64::engine::general_purpose::STANDARD.encode(data);
                items.push(json!({
                    "type": "image",
                    "mime_type": mime_type,
                    "data": b64,
                }));
            }
            _ => {
                return Err(RealtimeError::config(
                    "Live Interactions inline input supports only text and inline media parts",
                ));
            }
        }
    }
    Ok(Value::Array(items))
}

fn classify_wire_error(value: &Value) -> RealtimeError {
    let error_obj = value.get("error").unwrap_or(value);
    let code = error_obj.get("code").and_then(Value::as_str).unwrap_or("unknown");
    let message = error_obj.get("message").and_then(Value::as_str).unwrap_or("provider error");
    if is_expired_wire_error(code, message) {
        return RealtimeError::InteractionExpired;
    }
    if matches!(
        code,
        "unauthenticated" | "permission_denied" | "UNAUTHENTICATED" | "PERMISSION_DENIED"
    ) {
        return RealtimeError::AuthError(format!("Live Interactions error ({code}): {message}"));
    }
    RealtimeError::server(code, message)
}

fn is_expired_wire_error(code: &str, message: &str) -> bool {
    if code.eq_ignore_ascii_case("interaction_expired") || code.eq_ignore_ascii_case("not_found") {
        return true;
    }
    is_expired_message(message)
}

fn is_expired_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("invalid interaction_id")
        || lower.contains("already ended")
        || lower.contains("cannot be reconnected")
        || lower.contains("interaction_expired")
        || (lower.contains("interaction") && lower.contains("expired"))
        || lower.contains("interaction not found")
}

fn parse_modality_entries(value: Option<&Value>) -> Option<Vec<ModalityTokenCount>> {
    let entries = value?.as_array()?;
    let mut parsed = Vec::with_capacity(entries.len());
    for entry in entries {
        let modality = entry.get("modality").and_then(Value::as_str).map(str::to_owned);
        let token_count = entry
            .get("tokens")
            .or_else(|| entry.get("token_count"))
            .or_else(|| entry.get("tokenCount"))
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        if modality.is_some() || token_count.is_some() {
            parsed.push(ModalityTokenCount { modality, token_count });
        }
    }
    (!parsed.is_empty()).then_some(parsed)
}

fn u32_field(obj: &Value, keys: &[&str]) -> Option<u32> {
    for key in keys {
        if let Some(val) = obj.get(*key).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok())
        {
            return Some(val);
        }
    }
    None
}

/// Parse Live Interactions `usage` / `usage_update` JSON into provider-neutral [`Usage`].
pub(crate) fn parse_interactions_usage(val: &Value, cumulative: bool) -> Option<Usage> {
    if !val.is_object() {
        return None;
    }
    let prompt_token_count =
        u32_field(val, &["total_input_tokens", "input_tokens", "prompt_token_count"]);
    let response_token_count =
        u32_field(val, &["total_output_tokens", "output_tokens", "response_token_count"]);
    let total_token_count = u32_field(val, &["total_tokens", "total_token_count"]);
    let cached_content_token_count =
        u32_field(val, &["total_cached_tokens", "cached_tokens", "cached_content_token_count"]);
    let thoughts_token_count =
        u32_field(val, &["total_thought_tokens", "thought_tokens", "thoughts_token_count"]);
    let tool_use_prompt_token_count =
        u32_field(val, &["total_tool_use_tokens", "tool_use_prompt_token_count"]);

    if prompt_token_count.is_none() && response_token_count.is_none() && total_token_count.is_none()
    {
        return None;
    }

    Some(Usage {
        prompt_token_count,
        response_token_count,
        total_token_count,
        cached_content_token_count,
        thoughts_token_count,
        tool_use_prompt_token_count,
        prompt_tokens_details: parse_modality_entries(val.get("input_tokens_by_modality")),
        response_tokens_details: parse_modality_entries(val.get("output_tokens_by_modality")),
        cache_tokens_details: parse_modality_entries(val.get("cached_tokens_by_modality")),
        tool_use_prompt_tokens_details: None,
        cumulative,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LanguageCode, ToolBehavior, VadConfig};

    #[test]
    fn backend_debug_redacts_api_key() {
        let backend = GeminiInteractionsBackend::studio("super-secret-api-key-123");
        let rendered = format!("{backend:?}");
        assert!(rendered.contains("<redacted>"));
        assert!(!rendered.contains("super-secret-api-key-123"));
    }

    #[test]
    fn model_normalizes_bare_id() {
        let model =
            GeminiInteractionsModel::new(GeminiInteractionsBackend::studio("k"), "gemini-live-1");
        assert_eq!(model.model_id(), "models/gemini-live-1");
        let prefixed =
            GeminiInteractionsModel::with_default_model(GeminiInteractionsBackend::studio("k"));
        assert_eq!(prefixed.model_id(), "models/gemini-live-1");
    }

    #[test]
    fn build_create_request_emits_verified_wire_shape_and_draft_2020_12_tools() {
        let tool = ToolDefinition::new("submit_result")
            .with_description("Submit structured intake")
            .with_behavior(ToolBehavior::Blocking)
            .with_parameters(json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "kind": { "type": "string", "enum": ["callback", "info"] },
                    "phone": { "type": "string", "pattern": "^[0-9]{10}$", "minLength": 10, "maxLength": 10 }
                },
                "required": ["kind"],
                "allOf": [{
                    "if": { "properties": { "kind": { "const": "callback" } } },
                    "then": { "required": ["phone"] }
                }]
            }));

        let mut config = RealtimeConfig::default()
            .with_instruction("Be concise.")
            .with_voice("Puck")
            .with_language(LanguageCode::parse("fr-CA").unwrap())
            .with_vad(VadConfig {
                mode: VadMode::ServerVad,
                start_of_speech_sensitivity: Some(StartOfSpeechSensitivity::Low),
                end_of_speech_sensitivity: Some(EndOfSpeechSensitivity::High),
                prefix_padding_ms: Some(120),
                silence_duration_ms: Some(500),
                interrupt_response: Some(true),
                ..Default::default()
            })
            .with_transcription_language_codes(vec![
                LanguageCode::parse("fr-CA").unwrap(),
                LanguageCode::parse("en-US").unwrap(),
            ])
            .with_transcription_custom_vocabulary(["Kubernetes", "BigQuery"])
            .with_tool(tool);
        config.extra = Some(json!({
            "thinking_level": "MINIMAL",
            "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "seeded" }] }]
        }));

        let body = build_create_request("gemini-live-1", &config).expect("create request builds");
        assert_eq!(body["model"], json!("models/gemini-live-1"));
        assert_eq!(body["store"], json!(false));
        assert_eq!(body["system_instruction"], json!("Be concise."));
        assert_eq!(body["input_mode"], json!("silent"));
        assert!(body["input"].is_array());

        // Tools preserve Draft 2020-12 and omit legacy `behavior`.
        let tools = body["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["type"], json!("function"));
        assert!(tools[0].get("behavior").is_none());
        assert_eq!(tools[0]["parameters"]["additionalProperties"], json!(false));
        assert!(tools[0]["parameters"]["allOf"].is_array());
        assert_eq!(tools[0]["parameters"]["properties"]["phone"]["pattern"], json!("^[0-9]{10}$"));

        let gen_cfg = &body["generation_config"];
        assert_eq!(gen_cfg["thinking_level"], json!("minimal"));
        // speech_config must be a 1-element array.
        assert_eq!(gen_cfg["speech_config"], json!([{ "voice": "Puck", "language": "fr-CA" }]));
        assert_eq!(gen_cfg["audio_config"]["input_stream"], json!("audio/pcm;rate=16000"));
        assert_eq!(gen_cfg["audio_config"]["vad_mode"], json!("auto"));
        assert_eq!(gen_cfg["audio_config"]["start_of_speech_sensitivity"], json!("low"));
        assert_eq!(gen_cfg["audio_config"]["end_of_speech_sensitivity"], json!("high"));
        assert_eq!(gen_cfg["audio_config"]["prefix_padding_ms"], json!(120));
        assert_eq!(gen_cfg["audio_config"]["silence_duration_ms"], json!(500));
        assert!(gen_cfg["audio_config"].get("activity_handling").is_none());
        assert!(gen_cfg.get("enable_affective_dialog").is_none());
        assert_eq!(
            gen_cfg["transcription_config"],
            json!({
                "language_codes": ["fr-CA", "en-US"],
                "custom_vocabulary": ["Kubernetes", "BigQuery"]
            })
        );
    }

    #[test]
    fn build_create_request_rejects_affective_dialog_and_bad_thinking_level() {
        let cfg = RealtimeConfig::default().with_affective_dialog(true);
        let err = build_create_request("gemini-live-1", &cfg).unwrap_err();
        assert!(matches!(err, RealtimeError::ConfigError(_)), "{err:?}");

        let bad_thinking = RealtimeConfig {
            extra: Some(json!({ "thinking_level": "ultra" })),
            ..Default::default()
        };
        let err = build_create_request("gemini-live-1", &bad_thinking).unwrap_err();
        assert!(matches!(err, RealtimeError::ConfigError(_)), "{err:?}");
    }

    #[test]
    fn parse_interactions_usage_maps_cumulative_and_incremental_modality_splits() {
        let raw = json!({
            "total_input_tokens": 5216,
            "total_cached_tokens": 3098,
            "total_output_tokens": 170,
            "total_thought_tokens": 12,
            "total_tokens": 5386,
            "input_tokens_by_modality": [
                { "modality": "text", "tokens": 4176 },
                { "modality": "audio", "tokens": 1040 }
            ],
            "cached_tokens_by_modality": [
                { "modality": "text", "tokens": 2978 },
                { "modality": "audio", "tokens": 120 }
            ],
            "output_tokens_by_modality": [
                { "modality": "text", "tokens": 24 },
                { "modality": "audio", "tokens": 146 }
            ]
        });

        let cumulative = parse_interactions_usage(&raw, true).expect("cumulative usage");
        assert!(cumulative.cumulative);
        assert_eq!(cumulative.prompt_token_count, Some(5216));
        assert_eq!(cumulative.cached_content_token_count, Some(3098));
        assert_eq!(cumulative.thoughts_token_count, Some(12));
        let metered = crate::metering::RealtimeUsage::from_event_usage(&cumulative).unwrap();
        assert_eq!(metered.cached_text_input_tokens, Some(2978));
        assert_eq!(metered.cached_audio_input_tokens, Some(120));

        let incremental = parse_interactions_usage(&raw, false).expect("incremental usage");
        assert!(!incremental.cumulative);
    }

    #[test]
    fn expired_wire_error_maps_to_interaction_expired() {
        let bogus = json!({
            "event_type": "error",
            "error": { "code": "invalid_request", "message": "Invalid interaction_id." }
        });
        assert!(matches!(classify_wire_error(&bogus), RealtimeError::InteractionExpired));

        let ended = json!({
            "event_type": "error",
            "error": {
                "code": "invalid_request",
                "message": "Interaction has already ended and cannot be reconnected."
            }
        });
        assert!(matches!(classify_wire_error(&ended), RealtimeError::InteractionExpired));
    }

    #[test]
    fn translate_user_parts_always_emits_content_array() {
        let single =
            translate_user_parts(&[adk_core::types::Part::Text { text: "hi".into() }]).unwrap();
        assert_eq!(single, json!([{ "type": "text", "text": "hi" }]));
    }

    #[test]
    fn build_create_request_emits_empty_transcription_config_when_unpinned() {
        let cfg = RealtimeConfig::default().with_transcription();
        let body = build_create_request("gemini-live-1", &cfg).expect("create request builds");
        assert_eq!(body["generation_config"]["transcription_config"], json!({}));
    }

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
        // Premature flush before enqueue is a no-op.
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
            (Handoff, SendBestEffort("interaction.disconnect"))
        ));
        assert!(matches!(step(Handoff, CloseRequested), (Handoff, None)));
        assert!(matches!(
            step(Active, CloseRequested),
            (Ended(Aborted(Option::None)), SendBestEffort("interaction.cancel"))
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

        // Exhaustive monotonicity sweep: 6 EndOutcome variants x 12 LifecycleEvents.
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
    fn lifecycle_send_guard_rolls_back_before_enqueue_and_cancels_after_enqueue() {
        // Before enqueue: cancelled call rolls `Ending -> Active`
        // without disconnecting the transport.
        let lifecycle = Arc::new(LifecycleCell::new());
        assert_eq!(
            lifecycle.apply(LifecycleEvent::BeginEnd(PendingEnd::Complete)),
            LifecycleEffect::Proceed
        );
        let reader_cancel = CancellationToken::new();
        {
            let _guard = LifecycleSendGuard {
                lifecycle: Arc::clone(&lifecycle),
                reader_cancel: reader_cancel.clone(),
                armed: true,
            };
        }
        assert!(matches!(lifecycle.state.lock().phase, SessionLifecycle::Active));
        assert!(lifecycle.is_connected());
        assert!(!reader_cancel.is_cancelled());

        // After enqueue: cancelled call moves `Ending -> Ended(Aborted(None))`
        // (never `Active`, never `Detached`) and wakes blocked readers.
        assert_eq!(
            lifecycle.apply(LifecycleEvent::BeginEnd(PendingEnd::Detach)),
            LifecycleEffect::Proceed
        );
        {
            let guard = LifecycleSendGuard {
                lifecycle: Arc::clone(&lifecycle),
                reader_cancel: reader_cancel.clone(),
                armed: true,
            };
            guard.mark_enqueued();
        }
        assert!(matches!(
            lifecycle.state.lock().phase,
            SessionLifecycle::Ended(EndOutcome::Aborted(None))
        ));
        assert!(!lifecycle.is_connected());
        assert!(!lifecycle.is_gracefully_ended());
        assert!(reader_cancel.is_cancelled());
    }
}
