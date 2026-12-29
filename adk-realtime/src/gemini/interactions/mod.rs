//! Gemini Live Interactions API provider (`models/gemini-live-1`).
//!
//! Connects to Google's stateful Live Interactions endpoints (`POST /v1beta/interactions`
//! followed by `wss://generativelanguage.googleapis.com/v1beta/interactions/live`) completely
//! isolated from legacy `BidiGenerateContent` (`feature = "gemini"`).
//!
//! # Module Architecture (Sans-IO)
//!
//! - `wire`: Strongly-typed `serde` request/frame DTOs, Draft 2020-12 tool schema
//!   compilation, deferred audio base64 decoding, and usage/error decoders.
//! - `protocol`: Single pure, zero-`tokio`, zero-`unsafe` `ProtocolCore` owning
//!   Mealy `SessionLifecycle`, event buffering, turn-quiescence/barge-in fencing,
//!   and fail-closed `HashMap` RPC tool-call correlation.
//! - This module (`mod.rs`): Thin `reqwest` + `tokio-tungstenite` async shell holding
//!   one `ParkingMutex<ProtocolCore>` (never held across `.await`) with zero extra
//!   actor channel hops on the 20 ms audio path.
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

mod protocol;
mod wire;

use std::borrow::Cow;
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine;
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, Stream, StreamExt};
use parking_lot::Mutex as ParkingMutex;
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::Request as WsClientRequest;
use tokio_tungstenite::tungstenite::http::header::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tokio_util::sync::CancellationToken;

use crate::audio::{AudioChunk, AudioEncoding, AudioFormat};
use crate::config::{RealtimeConfig, ToolDefinition};
use crate::error::{RealtimeError, Result};
use crate::events::{ClientEvent, ServerEvent, ToolResponse};
use crate::model::RealtimeModel;
use crate::recovery::{
    RealtimeRecovery, RecoveredSession, RecoveryCause, RecoveryContext, RecoveryContinuity,
    RecoveryDisposition,
};
use crate::session::{
    BoxedSession, ContextMutationOutcome, DisconnectReason, RealtimeLifecycle, RealtimeSession,
    ToolDelivery,
};

use super::{GEMINI_VOICES, normalize_model_id};
use adk_gemini::provider_error::{ClassifiedGoogleError, extract_error_code_and_message};
use protocol::{
    IngestEffect, IngestOutcome, KeepaliveEligibility, LifecycleEffect, LifecycleEvent, PendingEnd,
    PollLifecycle, ProtocolCore, ToolResponsePlan,
};
pub use wire::InteractionsModelProfile;
use wire::{
    ClientFrame, ControlFrame, CreateAuthTokenRequest, CreateInteractionRequest, InputPart,
    ServerFrame, WireAuthTokenResponse, WireCreateResponse, build_create_request_dto,
    classify_wire_error, compile_interactions_tools, is_expired_message, refusal_to_realtime_error,
    translate_user_parts,
};

/// Default HTTP base URL for Gemini Live Interactions (`v1beta`).
pub const GEMINI_INTERACTIONS_HTTP_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";

/// Default WebSocket URL for Gemini Live Interactions (`v1beta`).
pub const GEMINI_INTERACTIONS_WS_URL: &str =
    "wss://generativelanguage.googleapis.com/v1beta/interactions/live";

/// Default GA Live Interactions model identifier.
pub const GEMINI_INTERACTIONS_DEFAULT_MODEL: &str = "models/gemini-live-1";

const WRITER_CHANNEL_CAPACITY: usize = 256;
const INPUT_AUDIO_FRAME_BYTES: usize = 640; // 20 ms @ 16 kHz mono PCM16LE
const MIN_SILENCE_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(50);
const MAX_SILENCE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(3600);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const COMPLETE_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const WRITER_ENQUEUE_TIMEOUT: Duration = Duration::from_millis(500);
const WRITER_JOIN_TIMEOUT: Duration = Duration::from_secs(1);

/// Single synchronous lock + wakeup cell wrapping [`ProtocolCore`].
struct ProtocolCell {
    core: ParkingMutex<ProtocolCore>,
    changed: tokio::sync::Notify,
}

impl ProtocolCell {
    fn new(connected_ack_seen: bool) -> Self {
        Self {
            core: ParkingMutex::new(ProtocolCore::new(connected_ack_seen)),
            changed: tokio::sync::Notify::new(),
        }
    }

    fn apply(&self, event: LifecycleEvent) -> LifecycleEffect {
        let effect = self.core.lock().apply_lifecycle(event);
        self.changed.notify_waiters();
        effect
    }

    fn mark_transport_closed(&self) {
        self.core.lock().mark_transport_closed();
        self.changed.notify_waiters();
    }

    fn record_server_close(&self, disconnect: DisconnectReason, expired: bool) {
        self.core.lock().record_server_close(disconnect, expired);
        self.changed.notify_waiters();
    }

    /// Transition `Pending -> Sending` under the lock and return an affine
    /// [`ToolSendClaim`] witness that commits on [`ToolSendClaim::commit`] or
    /// rolls back to `Pending` on drop. Returns `Ok(None)` for `DropStale`.
    fn claim_tool_send<'a>(&'a self, call_id: &'a str) -> Result<Option<ToolSendClaim<'a>>> {
        match self.core.lock().begin_tool_response(call_id)? {
            ToolResponsePlan::Send { name } => {
                Ok(Some(ToolSendClaim { core: &self.core, call_id: Some(call_id), name }))
            }
            ToolResponsePlan::DropStale => {
                tracing::debug!(
                    call_id = %call_id,
                    "dropping duplicate, settled, or interrupted Live Interactions tool response"
                );
                Ok(None)
            }
        }
    }
}

/// Linear affine witness for an in-flight Live Interactions `function_result`.
struct ToolSendClaim<'a> {
    core: &'a ParkingMutex<ProtocolCore>,
    call_id: Option<&'a str>,
    name: String,
}

impl ToolSendClaim<'_> {
    fn name(&self) -> &str {
        &self.name
    }

    /// Consumes the claim on confirmed enqueue, transitioning `Sending -> Settled`.
    fn commit(mut self) -> ToolDelivery {
        if let Some(call_id) = self.call_id.take() {
            self.core.lock().commit_tool_response_sent(call_id);
        }
        ToolDelivery::Sent
    }
}

impl Drop for ToolSendClaim<'_> {
    fn drop(&mut self) {
        if let Some(call_id) = self.call_id.take() {
            self.core.lock().rollback_tool_response_send(call_id);
        }
    }
}

struct OutboundCommand {
    message: Message,
    ack: Option<oneshot::Sender<Result<()>>>,
    /// `true` strictly for `input.audio.append` frames so non-audio writes
    /// (`function_result`, `input.video.append`, `Pong`, etc.) never reset the
    /// audio-scoped silence keepalive timer.
    is_audio: bool,
}

impl OutboundCommand {
    fn unacked(message: Message) -> Self {
        Self { message, ack: None, is_audio: false }
    }

    fn audio(message: Message) -> Self {
        Self { message, ack: None, is_audio: true }
    }
}

/// Serialized `640`-byte (20 ms @ 16 kHz mono PCM16LE) zero-PCM `input.audio.append`
/// frame cached once for O(1) refcount-cloned silence keepalive emission.
fn zero_pcm_silence_frame() -> &'static Utf8Bytes {
    static FRAME: OnceLock<Utf8Bytes> = OnceLock::new();
    FRAME.get_or_init(|| {
        let zeros = [0u8; INPUT_AUDIO_FRAME_BYTES];
        let b64 = base64::engine::general_purpose::STANDARD.encode(zeros);
        let json = serde_json::to_string(&ClientFrame::AudioAppend { data: &b64 })
            .expect("serializing static silence AudioAppend frame cannot fail");
        Utf8Bytes::from(json)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct KeepaliveInterval(Duration);

impl KeepaliveInterval {
    fn parse(duration: Duration) -> Result<Self> {
        if duration < MIN_SILENCE_KEEPALIVE_INTERVAL {
            return Err(RealtimeError::config(format!(
                "silence_keepalive interval must be at least {}ms, got {}ms",
                MIN_SILENCE_KEEPALIVE_INTERVAL.as_millis(),
                duration.as_millis()
            )));
        }
        if duration > MAX_SILENCE_KEEPALIVE_INTERVAL
            || tokio::time::Instant::now().checked_add(duration).is_none()
        {
            return Err(RealtimeError::config(format!(
                "silence_keepalive interval must be at most {}s, got {}s",
                MAX_SILENCE_KEEPALIVE_INTERVAL.as_secs(),
                duration.as_secs()
            )));
        }
        Ok(Self(duration))
    }

    fn parse_optional(interval: Option<Duration>) -> Result<Option<Self>> {
        interval.map(Self::parse).transpose()
    }

    fn next_deadline(self) -> Option<tokio::time::Instant> {
        tokio::time::Instant::now().checked_add(self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeepaliveSchedule {
    Disarmed,
    Armed(KeepaliveInterval),
}

impl KeepaliveSchedule {
    fn start(interval: Option<KeepaliveInterval>) -> (Self, tokio::time::Instant) {
        match interval.and_then(|iv| iv.next_deadline().map(|deadline| (iv, deadline))) {
            Some((iv, deadline)) => (Self::Armed(iv), deadline),
            None => (Self::Disarmed, tokio::time::Instant::now()),
        }
    }

    fn is_armed(self) -> bool {
        matches!(self, Self::Armed(_))
    }

    fn rearm(self, sleep: Pin<&mut tokio::time::Sleep>) -> Self {
        match self {
            Self::Armed(iv) => match iv.next_deadline() {
                Some(deadline) => {
                    sleep.reset(deadline);
                    Self::Armed(iv)
                }
                None => Self::Disarmed,
            },
            Self::Disarmed => Self::Disarmed,
        }
    }
}

/// Cancel-safe guard for `complete_silently()` and `suspend_detached()`.
///
/// Delegates cancellation policy directly to [`protocol::step`] via
/// [`LifecycleEvent::GuardDropped`]:
/// - before enqueue (`EndingPhase::Claimed`): rolls `Ending -> Active`;
/// - after enqueue (`EndingPhase::Flushing` / `DrainingComplete`): transitions
///   `Ending -> Ended(Aborted(None))`, closes transport, and wakes blocked readers.
struct LifecycleSendGuard {
    protocol: Arc<ProtocolCell>,
    reader_cancel: CancellationToken,
    armed: bool,
}

impl LifecycleSendGuard {
    fn new(session: &GeminiInteractionsSession) -> Self {
        Self {
            protocol: Arc::clone(&session.protocol),
            reader_cancel: session.reader_cancel.clone(),
            armed: true,
        }
    }

    fn mark_enqueued(&self) {
        let _ = self.protocol.apply(LifecycleEvent::WriterEnqueued);
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for LifecycleSendGuard {
    fn drop(&mut self) {
        if self.armed
            && self.protocol.apply(LifecycleEvent::GuardDropped) == LifecycleEffect::AbortTransport
        {
            self.reader_cancel.cancel();
        }
    }
}

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;
type WsSink = SplitSink<WsStream, Message>;
type WsSource = SplitStream<WsStream>;

/// Parsed credential classifying AI Studio Live Interactions capabilities.
///
/// Parsed once at backend construction so REST creation, `interaction.update`
/// eligibility, and WebSocket handshake authentication follow the credential type
/// without repeated string sniffing.
#[derive(Clone)]
pub enum InteractionsCredential {
    /// Standard AI Studio API key (`x-goog-api-key` header).
    ///
    /// Permits creating interactions (`POST /v1beta/interactions`), minting and
    /// revoking ephemeral `auth_tokens`, attaching WebSockets, and sending
    /// `interaction.update` frames.
    ApiKey(SecretString),
    /// Interaction-scoped ephemeral token (`auth_tokens/...`), attached to the
    /// WebSocket handshake via `?auth_token=...`.
    ///
    /// Permits [`GeminiInteractionsModel::attach`] only; rejects `connect()` and
    /// `mutate_context()` changes with [`RealtimeError::ConfigError`].
    EphemeralToken(SecretString),
}

impl std::fmt::Debug for InteractionsCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ApiKey(_) => f.debug_tuple("ApiKey").field(&"<redacted>").finish(),
            Self::EphemeralToken(_) => {
                f.debug_tuple("EphemeralToken").field(&"<redacted>").finish()
            }
        }
    }
}

impl InteractionsCredential {
    /// Parse a raw Studio credential string, classifying `"auth_tokens/..."`
    /// values as [`Self::EphemeralToken`] and all other keys as [`Self::ApiKey`].
    pub fn parse(raw: impl Into<String>) -> Self {
        let raw = raw.into();
        if raw.starts_with("auth_tokens/") {
            Self::EphemeralToken(SecretString::from(raw))
        } else {
            Self::ApiKey(SecretString::from(raw))
        }
    }

    /// Whether this credential can create new interactions via
    /// `POST /v1beta/interactions` (and perform `interaction.update` / token admin).
    pub const fn can_create_interaction(&self) -> bool {
        matches!(self, Self::ApiKey(_))
    }

    fn api_key_for_http(&self) -> Result<&str> {
        match self {
            Self::ApiKey(secret) => Ok(secret.expose_secret()),
            Self::EphemeralToken(_) => Err(RealtimeError::config(
                "ephemeral auth_token credentials cannot call API-key REST endpoints; use an API key backend",
            )),
        }
    }

    fn apply_ws_auth(&self, ws_url: &str) -> Result<WsClientRequest> {
        match self {
            Self::ApiKey(secret) => {
                let mut request = ws_url.into_client_request().map_err(|e| {
                    RealtimeError::connection(format!("failed to build WS request: {e}"))
                })?;
                let api_key = secret.expose_secret();
                if !api_key.is_empty() {
                    let header_value = HeaderValue::from_str(api_key).map_err(|_| {
                        RealtimeError::AuthError(
                            "API key contains invalid HTTP header bytes".to_string(),
                        )
                    })?;
                    request
                        .headers_mut()
                        .insert(HeaderName::from_static("x-goog-api-key"), header_value);
                }
                Ok(request)
            }
            Self::EphemeralToken(secret) => {
                let token = secret.expose_secret();
                if token.trim().is_empty() {
                    return Err(RealtimeError::AuthError(
                        "ephemeral auth_token must be non-empty".to_string(),
                    ));
                }
                let mut parsed = url::Url::parse(ws_url).map_err(|e| {
                    RealtimeError::connection(format!("invalid WebSocket URL: {e}"))
                })?;
                parsed.query_pairs_mut().append_pair("auth_token", token);
                parsed.as_str().into_client_request().map_err(|_| {
                    // Omit tungstenite error text so the signed `?auth_token=...` URL
                    // cannot leak into error strings or logs (CWE-532).
                    RealtimeError::connection(
                        "failed to build authenticated Live Interactions WS request",
                    )
                })
            }
        }
    }

    fn redact_secret<'a>(&self, message: &'a str) -> Cow<'a, str> {
        match self {
            Self::ApiKey(secret) | Self::EphemeralToken(secret) => {
                redact_secret_value(message, secret.expose_secret())
            }
        }
    }
}

#[derive(Clone, Copy)]
enum StudioRestOp {
    Create,
    CreateAuthToken,
    RevokeAuthToken,
}

const MAX_PROVIDER_ERROR_CODE_BYTES: usize = 64;
const MAX_PROVIDER_ERROR_MESSAGE_BYTES: usize = 256;

fn sanitize_provider_error_text(
    raw: Option<&str>,
    default: &str,
    max_bytes: usize,
    credential: Option<&InteractionsCredential>,
) -> String {
    let base = raw.map(str::trim).filter(|m| !m.is_empty()).unwrap_or(default);
    let redacted = match credential {
        Some(cred) => cred.redact_secret(base),
        None => Cow::Borrowed(base),
    };
    if redacted.len() <= max_bytes {
        redacted.into_owned()
    } else {
        let mut end = max_bytes;
        while !redacted.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &redacted[..end])
    }
}

fn sanitize_create_error_message(
    raw: Option<&str>,
    credential: Option<&InteractionsCredential>,
) -> String {
    sanitize_provider_error_text(
        raw,
        "request failed",
        MAX_PROVIDER_ERROR_MESSAGE_BYTES,
        credential,
    )
}

impl StudioRestOp {
    fn method(self) -> reqwest::Method {
        match self {
            Self::Create | Self::CreateAuthToken => reqwest::Method::POST,
            Self::RevokeAuthToken => reqwest::Method::DELETE,
        }
    }

    fn op_label(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::CreateAuthToken => "create auth_token",
            Self::RevokeAuthToken => "revoke auth_token",
        }
    }

    fn transport_label(self) -> &'static str {
        match self {
            Self::Create => "POST /interactions",
            Self::CreateAuthToken => "POST /interactions/{id}/auth_tokens",
            Self::RevokeAuthToken => "DELETE /interactions/{id}/auth_tokens/{token}",
        }
    }

    #[cfg(test)]
    fn classify_http_error(
        self,
        status: reqwest::StatusCode,
        response_text: &str,
    ) -> RealtimeError {
        self.classify_http_error_with_credential(status, response_text, None)
    }

    fn classify_http_error_with_credential(
        self,
        status: reqwest::StatusCode,
        response_text: &str,
        credential: Option<&InteractionsCredential>,
    ) -> RealtimeError {
        let op_label = self.op_label();
        match (self, status.as_u16()) {
            // Omit provider response body on token REST ops so echoed auth_tokens
            // can never enter error strings or logs (CWE-532).
            (Self::CreateAuthToken | Self::RevokeAuthToken, 401 | 403) => {
                RealtimeError::AuthError(format!("Live Interactions auth rejected (HTTP {status})"))
            }
            (Self::Create, 401 | 403) => {
                let classified =
                    ClassifiedGoogleError::parse_envelope(Some(status.as_u16()), response_text);
                refusal_to_realtime_error(classified, &format!("HTTP {status}")).unwrap_or_else(
                    || {
                        RealtimeError::AuthError(format!(
                            "Live Interactions auth rejected (HTTP {status}; {})",
                            classified.sanitized_label()
                        ))
                    },
                )
            }
            (Self::Create | Self::CreateAuthToken, 404) => RealtimeError::InteractionExpired,
            // Omit provider response body on token REST ops so echoed auth_tokens
            // can never enter error strings or logs (CWE-532).
            (Self::CreateAuthToken | Self::RevokeAuthToken, 400) => {
                RealtimeError::config(format!("Live Interactions {op_label} rejected (HTTP 400)"))
            }
            (Self::CreateAuthToken | Self::RevokeAuthToken, code) => RealtimeError::server(
                code.to_string(),
                format!("Live Interactions {op_label} failed (HTTP {status})"),
            ),
            (Self::Create, code) => {
                let classified = ClassifiedGoogleError::parse_envelope(Some(code), response_text);
                if code == 400
                    && let Some(refusal) =
                        refusal_to_realtime_error(classified, &format!("HTTP {status}"))
                {
                    return refusal;
                }
                let (err_code, raw_msg) = extract_error_code_and_message(code, response_text);
                let err_code = sanitize_provider_error_text(
                    err_code.as_deref(),
                    "",
                    MAX_PROVIDER_ERROR_CODE_BYTES,
                    credential,
                );
                let err_msg = sanitize_create_error_message(raw_msg.as_deref(), credential);
                if code == 400 {
                    RealtimeError::config(format!(
                        "Live Interactions {op_label} rejected (HTTP 400 {err_code}): {err_msg}"
                    ))
                } else {
                    RealtimeError::server(code.to_string(), err_msg)
                }
            }
        }
    }
}

/// Authentication and endpoint configuration for Gemini Live Interactions.
#[derive(Debug, Clone)]
pub enum GeminiInteractionsBackend {
    /// AI Studio Live Interactions backend (API key or ephemeral `auth_tokens/...`).
    Studio {
        /// Parsed credential determining REST/WebSocket capabilities.
        credential: InteractionsCredential,
        /// Optional HTTP base URL override (defaults to [`GEMINI_INTERACTIONS_HTTP_BASE`]).
        http_base_url: Option<String>,
        /// Optional WebSocket URL override (defaults to [`GEMINI_INTERACTIONS_WS_URL`]).
        ws_url: Option<String>,
    },
}

impl GeminiInteractionsBackend {
    fn from_credential(
        credential: InteractionsCredential,
        http_base_url: Option<String>,
        ws_url: Option<String>,
    ) -> Self {
        Self::Studio { credential, http_base_url, ws_url }
    }

    /// Create a backend targeting AI Studio's default Live Interactions endpoints.
    ///
    /// Automatically classifies `"auth_tokens/..."` values as
    /// [`InteractionsCredential::EphemeralToken`] and all other keys as
    /// [`InteractionsCredential::ApiKey`].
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
        Self::from_credential(InteractionsCredential::parse(api_key), None, None)
    }

    /// Create an AI Studio backend explicitly authenticated with an
    /// interaction-scoped ephemeral token (`?auth_token=...` on WebSocket attach).
    pub fn studio_ephemeral(token: impl Into<String>) -> Self {
        Self::from_credential(
            InteractionsCredential::EphemeralToken(SecretString::from(token.into())),
            None,
            None,
        )
    }

    /// Create an AI Studio backend with explicit HTTP and WebSocket base URLs
    /// (for local mocks or custom reverse proxies).
    pub fn studio_with_endpoints(
        api_key: impl Into<String>,
        http_base_url: impl Into<String>,
        ws_url: impl Into<String>,
    ) -> Self {
        Self::from_credential(
            InteractionsCredential::parse(api_key),
            Some(http_base_url.into()),
            Some(ws_url.into()),
        )
    }

    /// Create an AI Studio ephemeral-token backend with explicit HTTP and
    /// WebSocket base URLs (for local mocks or custom reverse proxies).
    pub fn studio_ephemeral_with_endpoints(
        token: impl Into<String>,
        http_base_url: impl Into<String>,
        ws_url: impl Into<String>,
    ) -> Self {
        Self::from_credential(
            InteractionsCredential::EphemeralToken(SecretString::from(token.into())),
            Some(http_base_url.into()),
            Some(ws_url.into()),
        )
    }

    /// Return the parsed credential capability wrapper for this backend.
    pub fn credential(&self) -> &InteractionsCredential {
        match self {
            Self::Studio { credential, .. } => credential,
        }
    }

    fn http_base_url(&self) -> &str {
        match self {
            Self::Studio { http_base_url, .. } => http_base_url
                .as_deref()
                .unwrap_or(GEMINI_INTERACTIONS_HTTP_BASE)
                .trim_end_matches('/'),
        }
    }

    fn websocket_url(&self) -> &str {
        match self {
            Self::Studio { ws_url, .. } => ws_url.as_deref().unwrap_or(GEMINI_INTERACTIONS_WS_URL),
        }
    }

    async fn send_studio_rest<B: serde::Serialize + ?Sized>(
        &self,
        op: StudioRestOp,
        segments: &[&str],
        body: Option<&B>,
    ) -> Result<String> {
        let api_key = self.credential().api_key_for_http()?;
        let url = build_interaction_url(self.http_base_url(), segments)?;
        let client = interactions_http_client(is_loopback_url(url.as_str()))?;
        let mut req = client.request(op.method(), url);
        if let Some(payload) = body {
            req = req.json(payload);
        }
        if !api_key.is_empty() {
            req = req.header("x-goog-api-key", api_key);
        }
        let response = req.send().await.map_err(|e| {
            // Strip URL so revoked auth_token path segments never enter logs or errors.
            RealtimeError::connection(format!(
                "{} failed: {}",
                op.transport_label(),
                e.without_url()
            ))
        })?;
        let status = response.status();
        let response_text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(op.classify_http_error_with_credential(
                status,
                &response_text,
                Some(self.credential()),
            ));
        }
        Ok(response_text)
    }

    /// Mint an interaction-scoped ephemeral token via
    /// `POST /v1beta/interactions/{interaction_id}/auth_tokens`.
    ///
    /// Requires an [`InteractionsCredential::ApiKey`] backend; fails with
    /// [`RealtimeError::ConfigError`] when called on an ephemeral-token backend.
    pub async fn create_auth_token(
        &self,
        interaction_id: &str,
        expire_time: Option<&str>,
    ) -> Result<SecretString> {
        let interaction_id = validate_path_segment("interaction_id", interaction_id)?;
        let response_text = self
            .send_studio_rest(
                StudioRestOp::CreateAuthToken,
                &["interactions", interaction_id, "auth_tokens"],
                Some(&CreateAuthTokenRequest { expire_time }),
            )
            .await?;
        let parsed: WireAuthTokenResponse = serde_json::from_str(&response_text)
            .map_err(|e| RealtimeError::protocol(format!("invalid create auth_token JSON: {e}")))?;
        let token = parsed.into_token().ok_or_else(|| {
            RealtimeError::protocol(
                "POST /interactions/{id}/auth_tokens response missing non-empty token",
            )
        })?;
        Ok(SecretString::from(token))
    }

    /// Revoke an interaction-scoped ephemeral token via
    /// `DELETE /v1beta/interactions/{interaction_id}/auth_tokens/{token}`.
    ///
    /// Accepts either `"auth_tokens/<id>"` or a bare `"<id>"`. Requires an
    /// [`InteractionsCredential::ApiKey`] backend.
    pub async fn revoke_auth_token(&self, interaction_id: &str, token: &str) -> Result<()> {
        let interaction_id = validate_path_segment("interaction_id", interaction_id)?;
        let bare_token = token.strip_prefix("auth_tokens/").unwrap_or(token);
        let bare_token = validate_path_segment("auth_token", bare_token)?;
        self.send_studio_rest::<()>(
            StudioRestOp::RevokeAuthToken,
            &["interactions", interaction_id, "auth_tokens", bare_token],
            None,
        )
        .await?;
        Ok(())
    }
}

/// Factory for Gemini Live Interactions sessions (`models/gemini-live-1`, `models/gemini-live-duplex-1`).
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
    profile: InteractionsModelProfile,
    silence_keepalive: Option<Duration>,
    complete_drain_timeout: Duration,
}

impl GeminiInteractionsModel {
    /// Create a Live Interactions model targeting `model_id`.
    ///
    /// A bare model name such as `"gemini-live-1"` is normalized to `"models/gemini-live-1"`.
    pub fn new(backend: GeminiInteractionsBackend, model_id: impl Into<String>) -> Self {
        let normalized = normalize_model_id(&model_id.into());
        let profile = InteractionsModelProfile::from_model_id(&normalized);
        Self {
            backend,
            model_id: normalized,
            profile,
            silence_keepalive: profile.default_silence_keepalive(),
            complete_drain_timeout: COMPLETE_DRAIN_TIMEOUT,
        }
    }

    /// Create a Live Interactions model targeting [`GEMINI_INTERACTIONS_DEFAULT_MODEL`].
    pub fn with_default_model(backend: GeminiInteractionsBackend) -> Self {
        Self::new(backend, GEMINI_INTERACTIONS_DEFAULT_MODEL)
    }

    /// Return the parsed [`InteractionsModelProfile`] for this model.
    pub fn profile(&self) -> InteractionsModelProfile {
        self.profile
    }

    /// Override the direct-WebSocket zero-PCM silence keepalive interval.
    ///
    /// Defaults to `Some(Duration::from_millis(200))` on `gemini-live-duplex-1`
    /// and `None` on other models. Values below `50ms` fail validation at
    /// `connect()` / `attach()` with [`RealtimeError::ConfigError`].
    pub fn with_silence_keepalive(mut self, interval: Option<Duration>) -> Self {
        self.silence_keepalive = interval;
        self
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
    /// after [`RealtimeSession::suspend_detached`] or with an ephemeral
    /// `auth_tokens/...` credential) without creating a new interaction.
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
        let mut session = GeminiInteractionsSession::attach_with_keepalive(
            self.backend.clone(),
            &self.model_id,
            interaction_id.into(),
            config,
            self.silence_keepalive,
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
        let mut session = GeminiInteractionsSession::connect_with_keepalive(
            self.backend.clone(),
            &self.model_id,
            config,
            self.silence_keepalive,
        )
        .await?;
        session.complete_drain_timeout = self.complete_drain_timeout;
        Ok(Box::new(session))
    }
}

/// Active Gemini Live Interactions session over WebSocket.
pub struct GeminiInteractionsSession {
    interaction_id: String,
    protocol: Arc<ProtocolCell>,
    cancel_token: Arc<Mutex<CancellationToken>>,
    reader_cancel: CancellationToken,
    outbound_tx: mpsc::Sender<OutboundCommand>,
    writer_task: Arc<Mutex<Option<JoinHandle<()>>>>,
    receiver: Arc<Mutex<Option<WsSource>>>,
    vad_manual: bool,
    thinking_active: bool,
    started_with_tools: bool,
    profile: InteractionsModelProfile,
    silence_keepalive: Option<KeepaliveInterval>,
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
    /// Returns [`RealtimeError::ConfigError`] when the backend uses an ephemeral
    /// `auth_tokens/...` credential or the configuration requests unsupported
    /// fields (such as `affective_dialog: Some(true)`, `extra.store: true`,
    /// `VadMode::None` on `gemini-live-duplex-1`, or invalid `thinking_level`),
    /// [`RealtimeError::AuthError`] on authentication rejection, or
    /// [`RealtimeError::ConnectionError`] on transport failures.
    pub async fn connect(
        backend: GeminiInteractionsBackend,
        model: &str,
        config: RealtimeConfig,
    ) -> Result<Self> {
        let normalized_model = normalize_model_id(model);
        let profile = InteractionsModelProfile::from_model_id(&normalized_model);
        Self::connect_with_keepalive(
            backend,
            &normalized_model,
            config,
            profile.default_silence_keepalive(),
        )
        .await
    }

    async fn connect_with_keepalive(
        backend: GeminiInteractionsBackend,
        model: &str,
        config: RealtimeConfig,
        silence_keepalive: Option<Duration>,
    ) -> Result<Self> {
        adk_core::ensure_crypto_provider();
        if !backend.credential().can_create_interaction() {
            return Err(RealtimeError::config(
                "ephemeral auth_token credentials cannot create interactions via POST /v1beta/interactions; use GeminiInteractionsModel::attach(interaction_id, config) instead",
            ));
        }
        let silence_keepalive = KeepaliveInterval::parse_optional(silence_keepalive)?;
        let normalized_model = normalize_model_id(model);
        let create_body = build_create_request_dto(&normalized_model, &config)?;
        let interaction_id = create_interaction(&backend, &create_body).await?;
        Self::attach_with_deadline(
            backend,
            &normalized_model,
            interaction_id,
            config,
            Instant::now() + HANDSHAKE_TIMEOUT,
            true,
            silence_keepalive,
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
        let normalized_model = normalize_model_id(model);
        let profile = InteractionsModelProfile::from_model_id(&normalized_model);
        Self::attach_with_keepalive(
            backend,
            &normalized_model,
            interaction_id,
            config,
            profile.default_silence_keepalive(),
        )
        .await
    }

    async fn attach_with_keepalive(
        backend: GeminiInteractionsBackend,
        model: &str,
        interaction_id: String,
        config: RealtimeConfig,
        silence_keepalive: Option<Duration>,
    ) -> Result<Self> {
        adk_core::ensure_crypto_provider();
        let silence_keepalive = KeepaliveInterval::parse_optional(silence_keepalive)?;
        let normalized_model = normalize_model_id(model);
        Self::attach_with_deadline(
            backend,
            &normalized_model,
            interaction_id,
            config,
            Instant::now() + HANDSHAKE_TIMEOUT,
            true,
            silence_keepalive,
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
        silence_keepalive: Option<KeepaliveInterval>,
    ) -> Result<Self> {
        if interaction_id.trim().is_empty() {
            return Err(RealtimeError::config("interaction_id must be non-empty"));
        }
        let profile = InteractionsModelProfile::from_model_id(normalized_model);
        let parsed_cfg = profile.parse_config(&config)?;
        let thinking_active = parsed_cfg.thinking_active;
        let vad_manual = parsed_cfg.audio_config.is_manual();

        let ws_url = backend.websocket_url();
        let request = backend.credential().apply_ws_auth(ws_url)?;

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
            .map_err(|e| {
                let raw = e.to_string();
                let sanitized = backend.credential().redact_secret(&raw);
                RealtimeError::connection(format!("WebSocket connect error: {sanitized}"))
            })?;

        let (mut sink, mut source) = ws_stream.split();
        let connect_text = serde_json::to_string(&ClientFrame::Connect { id: &interaction_id })?;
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
                        _ => pre_queue.push_back(value),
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

        let protocol = Arc::new(ProtocolCell::new(true));
        let cancel_token = CancellationToken::new();
        let (outbound_tx, outbound_rx) = mpsc::channel(WRITER_CHANNEL_CAPACITY);
        let writer_task = spawn_writer_task(
            sink,
            outbound_rx,
            cancel_token.clone(),
            Arc::clone(&protocol),
            silence_keepalive,
        );

        let started_with_tools = config.tools.as_ref().is_some_and(|tools| !tools.is_empty());
        let (replacement_deadline_tx, replacement_deadline_rx) = watch::channel(None);

        let session = Self {
            interaction_id: interaction_id.clone(),
            protocol,
            cancel_token: Arc::new(Mutex::new(cancel_token)),
            reader_cancel: CancellationToken::new(),
            outbound_tx,
            writer_task: Arc::new(Mutex::new(Some(writer_task))),
            receiver: Arc::new(Mutex::new(Some(source))),
            vad_manual,
            thinking_active,
            started_with_tools,
            profile,
            silence_keepalive,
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
            session.protocol.core.lock().push_event(ServerEvent::SessionCreated {
                event_id: uuid::Uuid::new_v4().to_string(),
                session: session_payload,
            });
        }
        for early in pre_queue {
            let parsed =
                ServerFrame::from_value(early).map(|frame| frame.decode_outside_lock(false));
            let (_, outcome) = session.protocol.core.lock().ingest_frame(parsed, 0);
            session.execute_ingest_outcome(outcome);
        }

        Ok(session)
    }

    /// The immutable server-side Live Interaction identifier.
    pub fn interaction_id(&self) -> &str {
        &self.interaction_id
    }

    /// The resolved [`InteractionsModelProfile`] for this session.
    pub fn profile(&self) -> InteractionsModelProfile {
        self.profile
    }

    /// Gracefully end the interaction by sending `interaction.complete` and
    /// draining final server usage metadata.
    ///
    /// Unlike [`RealtimeSession::complete_silently`] (which sends
    /// `interaction.cancel` under active thinking to suppress wrap-up speech),
    /// this always sends `interaction.complete`.
    pub async fn complete(&self) -> Result<bool> {
        self.end_with_drain(ControlFrame::Complete).await
    }

    /// Whether the session is currently quiescent for a native `interaction.update`.
    ///
    /// Live Interactions accepts `interaction.update` both when idle and when paused
    /// at `function_call` / `requires_action` awaiting `function_result` (enabling
    /// stage-transition prompt/tool swaps before sending the tool result), while
    /// blocking updates during active caller speech or active model audio/generation.
    pub fn is_turn_idle(&self) -> bool {
        self.protocol.core.lock().is_turn_idle()
    }

    async fn send_frame(&self, frame: &ClientFrame<'_>) -> Result<()> {
        self.protocol.core.lock().ensure_writable()?;
        let text = serde_json::to_string(frame)?;
        let cmd = if matches!(frame, ClientFrame::AudioAppend { .. }) {
            OutboundCommand::audio(Message::Text(text.into()))
        } else {
            OutboundCommand::unacked(Message::Text(text.into()))
        };
        match tokio::time::timeout(WRITER_ENQUEUE_TIMEOUT, self.outbound_tx.send(cmd)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => {
                self.protocol.mark_transport_closed();
                Err(RealtimeError::connection("outbound WebSocket writer channel closed"))
            }
            Err(_) => {
                // Enqueue timeout is terminal for this transport so state cannot drift.
                self.protocol.mark_transport_closed();
                self.reader_cancel.cancel();
                Err(RealtimeError::Timeout(
                    "timed out enqueueing outbound Live Interactions frame".to_string(),
                ))
            }
        }
    }

    async fn send_confirmed_control_frame(
        &self,
        guard: &LifecycleSendGuard,
        control: ControlFrame,
    ) -> Result<()> {
        if !self.protocol.core.lock().is_transport_open() {
            return Err(RealtimeError::NotConnected);
        }
        let event_type = control.event_type();
        let text = serde_json::to_string(&control.as_client_frame())?;
        let (ack_tx, ack_rx) = oneshot::channel();
        let cmd = OutboundCommand {
            message: Message::Text(text.into()),
            ack: Some(ack_tx),
            is_audio: false,
        };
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

    async fn send_control_best_effort(&self, control: ControlFrame) {
        if let Ok(text) = serde_json::to_string(&control.as_client_frame()) {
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
        let protocol = Arc::clone(&self.protocol);
        let outbound_tx = self.outbound_tx.clone();
        let reader_cancel = self.reader_cancel.clone();
        let writer_task = Arc::clone(&self.writer_task);
        let cancel_token = Arc::clone(&self.cancel_token);
        let receiver = Arc::clone(&self.receiver);
        let handle = tokio::spawn(async move {
            protocol.mark_transport_closed();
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
        if let LifecycleEffect::SendBestEffort(control) =
            self.protocol.apply(LifecycleEvent::BeginHandoff)
        {
            self.send_control_best_effort(control).await;
        }
        self.shutdown_writer().await;
    }

    fn execute_ingest_outcome(&self, outcome: IngestOutcome) {
        match outcome {
            IngestOutcome::IgnoredMalformedDrain { bytes } => {
                tracing::debug!(
                    frame_bytes = bytes,
                    "ignoring malformed trailing JSON frame during DrainingComplete"
                );
            }
            IngestOutcome::Applied(effects) => {
                for effect in effects {
                    match effect {
                        IngestEffect::NotifyWaiters => {
                            self.protocol.changed.notify_waiters();
                        }
                        IngestEffect::AbortTransport => {
                            self.reader_cancel.cancel();
                        }
                        IngestEffect::SetPlannedRotation(dur) => {
                            let _ = self.replacement_deadline_tx.send(Some(Instant::now() + dur));
                            tracing::info!(
                                time_left_ms = u64::try_from(dur.as_millis()).unwrap_or(u64::MAX),
                                "Gemini Live Interactions requested planned reconnection"
                            );
                        }
                        IngestEffect::ClearPlannedRotation => {
                            let _ = self.replacement_deadline_tx.send(None);
                        }
                    }
                }
            }
        }
    }

    /// Three-stage Sans-IO inbound text pipeline:
    /// 1. Parse JSON [`ServerFrame`] outside the lock.
    /// 2. Decode base64 audio outside the lock (skipping early once monotonic
    ///    post-enqueue suppression is active).
    /// 3. Lock [`ProtocolCore`] **once** to re-verify suppression, mutate state,
    ///    commit `event_queue`, and pop the next reader verdict.
    fn process_incoming_text(&self, text: &str) -> Result<Option<Option<ServerEvent>>> {
        let skip_decode = self.protocol.core.lock().is_monotonically_suppressing_output();
        let parsed = ServerFrame::parse(text).map(|f| f.decode_outside_lock(skip_decode));

        let (ingest_res, outcome, poll) = {
            let mut core = self.protocol.core.lock();
            let (res, outcome) = core.ingest_frame(parsed, text.len());
            let poll = if res.is_ok() { Some(core.poll_lifecycle()) } else { None };
            (res, outcome, poll)
        };
        self.execute_ingest_outcome(outcome);
        ingest_res?;

        match poll.expect("poll present when ingest_res is Ok") {
            PollLifecycle::Event(event) => Ok(Some(Some(event))),
            PollLifecycle::Error(err) => Err(err),
            PollLifecycle::Closed => Ok(Some(None)),
            PollLifecycle::ReadTransport => Ok(None),
        }
    }

    /// Drain-loop frame handler used when `complete_silently()` directly owns
    /// `self.receiver` (no concurrent `receive_raw()` reader).
    fn handle_complete_drain_frame(&self, text: &str) -> Result<()> {
        let parsed = ServerFrame::parse(text);
        let (res, outcome) = self.protocol.core.lock().ingest_frame(parsed, text.len());
        self.execute_ingest_outcome(outcome);
        res
    }

    async fn receive_raw(&self) -> Option<Result<ServerEvent>> {
        match self.protocol.core.lock().poll_lifecycle() {
            PollLifecycle::Event(event) => return Some(Ok(event)),
            PollLifecycle::Error(err) => return Some(Err(err)),
            PollLifecycle::Closed => return None,
            PollLifecycle::ReadTransport => {}
        }

        let mut rx_guard = self.receiver.lock().await;
        // Recheck buffered usage and terminal state after acquiring the receiver:
        // `complete_silently()` may have drained final `Usage` and released the
        // lock while this reader was waiting.
        match self.protocol.core.lock().poll_lifecycle() {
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
                    let buffered = {
                        let mut core = self.protocol.core.lock();
                        core.mark_transport_closed();
                        core.pop_event()
                    };
                    self.protocol.changed.notify_waiters();
                    if let Some(event) = buffered {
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
                    self.protocol.record_server_close(DisconnectReason { code, reason }, expired);
                    *rx_guard = None;
                    if expired {
                        return Some(Err(RealtimeError::InteractionExpired));
                    }
                    return None;
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    *rx_guard = None;
                    self.protocol.mark_transport_closed();
                    return Some(Err(RealtimeError::connection(format!("receive error: {e}"))));
                }
                None => {
                    *rx_guard = None;
                    self.protocol.mark_transport_closed();
                    return None;
                }
            }
        }
    }
}

#[async_trait]
impl RealtimeRecovery for GeminiInteractionsSession {
    fn classify(&self, cause: &RecoveryCause) -> RecoveryDisposition {
        self.protocol.core.lock().classify_recovery(cause)
    }

    fn classify_attempt_error(&self, error: &RealtimeError) -> RecoveryDisposition {
        match error {
            RealtimeError::InteractionExpired
            | RealtimeError::AuthError(_)
            | RealtimeError::ProviderRefused { .. }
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
        let tool_snapshot = {
            let core = self.protocol.core.lock();
            if core.is_expired() {
                return Err(RealtimeError::InteractionExpired);
            }
            core.snapshot_tool_correlation()
        };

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
            self.silence_keepalive,
        )
        .await
        {
            Ok(mut candidate) => {
                candidate.complete_drain_timeout = self.complete_drain_timeout;
                if candidate.interaction_id == self.interaction_id {
                    candidate.started_with_tools = self.started_with_tools;
                    candidate.protocol.core.lock().restore_tool_correlation(tool_snapshot);
                }
                let recovered: Arc<dyn RealtimeSession> = Arc::new(candidate);
                Ok(RecoveredSession::new(recovered, RecoveryContinuity::Resumed))
            }
            Err(RealtimeError::InteractionExpired) => {
                let _ = self.protocol.apply(LifecycleEvent::ServerExpired);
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
        self.protocol.core.lock().is_connected()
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
        self.protocol.core.lock().disconnect_reason()
    }

    #[cfg(any(test, feature = "recovery-test-utils"))]
    async fn force_transport_break(&self) -> Result<()> {
        self.protocol.mark_transport_closed();
        self.cancel_token.lock().await.cancel();
        if let Some(handle) = self.writer_task.lock().await.take() {
            handle.abort();
        }
        Ok(())
    }

    async fn send_audio(&self, audio: &AudioChunk) -> Result<()> {
        let pcm_16k: Cow<'_, [u8]> = match (
            audio.format.encoding,
            audio.format.sample_rate,
            audio.format.channels,
        ) {
            (AudioEncoding::Pcm16, 16000, 1) => {
                if !audio.data.len().is_multiple_of(2) {
                    return Err(RealtimeError::audio(format!(
                        "16kHz PCM16 chunk must have even byte length, got {}",
                        audio.data.len()
                    )));
                }
                Cow::Borrowed(&audio.data)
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
                Cow::Owned(pcm16_16k)
            }
            (AudioEncoding::G711Ulaw, 8000, 1) => {
                let samples_8k = crate::audio::g711::decode_ulaw_frame(&audio.data);
                let mut pcm16_16k = Vec::with_capacity(samples_8k.len() * 4);
                for &sample in &samples_8k {
                    let le = sample.to_le_bytes();
                    pcm16_16k.extend_from_slice(&le);
                    pcm16_16k.extend_from_slice(&le);
                }
                Cow::Owned(pcm16_16k)
            }
            _ => {
                return Err(RealtimeError::audio(format!(
                    "Live Interactions supports mono PCM16 (16kHz/8kHz) or 8kHz G.711 u-law, got {:?}",
                    audio.format
                )));
            }
        };
        if pcm_16k.is_empty() {
            return Ok(());
        }
        // Chunk bursts into <= 640-byte (20 ms @ 16 kHz mono PCM16LE) wire frames
        // with zero buffering latency on smaller chunks.
        for chunk in pcm_16k.chunks(INPUT_AUDIO_FRAME_BYTES) {
            let b64 = base64::engine::general_purpose::STANDARD.encode(chunk);
            self.send_audio_base64(&b64).await?;
        }
        Ok(())
    }

    async fn send_audio_base64(&self, audio_base64: &str) -> Result<()> {
        self.send_frame(&ClientFrame::AudioAppend { data: audio_base64 }).await
    }

    async fn send_text(&self, text: &str) -> Result<()> {
        if !self.profile.supports_mid_session_input() {
            return Err(RealtimeError::config(
                "gemini-live-duplex-1 does not support mid-session discrete text input; seed initial context via config.extra.input at connect time",
            ));
        }
        self.send_frame(&ClientFrame::Input { content: vec![InputPart::Text { text }] }).await
    }

    async fn send_video_frame(&self, mime_type: &str, data_base64: &str) -> Result<()> {
        self.send_frame(&ClientFrame::VideoAppend { mime_type, data: data_base64 }).await
    }

    async fn send_tool_response(&self, response: ToolResponse) -> Result<()> {
        self.send_tool_response_checked(response).await.map(|_| ())
    }

    async fn send_tool_response_checked(&self, response: ToolResponse) -> Result<ToolDelivery> {
        let Some(claim) = self.protocol.claim_tool_send(&response.call_id)? else {
            return Ok(ToolDelivery::Suppressed);
        };
        self.send_frame(&ClientFrame::FunctionResult {
            call_id: &response.call_id,
            name: claim.name(),
            is_error: false,
            result: &response.output,
        })
        .await?;
        Ok(claim.commit())
    }

    async fn send_tool_output_checked(&self, response: ToolResponse) -> Result<ToolDelivery> {
        self.send_tool_response_checked(response).await
    }

    async fn begin_activity(&self) -> Result<()> {
        if !self.vad_manual {
            return Ok(());
        }
        if self.protocol.core.lock().try_open_activity() {
            self.send_frame(&ClientFrame::ActivityStart).await?;
        }
        Ok(())
    }

    async fn commit_audio(&self) -> Result<()> {
        if self.vad_manual {
            if self.protocol.core.lock().try_close_activity() {
                self.send_frame(&ClientFrame::ActivityEnd).await?;
            }
        } else {
            self.send_frame(&ClientFrame::AudioStop).await?;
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
                if !self.profile.supports_mid_session_input() {
                    return Err(RealtimeError::config(
                        "gemini-live-duplex-1 does not support mid-session ClientEvent::Message input; seed initial context via config.extra.input at connect time",
                    ));
                }
                if role != "user" {
                    return Err(RealtimeError::config(format!(
                        "Live Interactions mid-session input only accepts role 'user', got '{role}'"
                    )));
                }
                let content = translate_user_parts(&parts)?;
                self.send_frame(&ClientFrame::Input { content }).await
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
        // Empirical finding #4209 Q3: under `minimal` / omitted `gemini-live-1` thinking,
        // `interaction.complete` closes with 0 B trailing audio and flushes final usage on
        // `interaction.completed`. Under active thinking (`low`/`medium`/`high`, or omitted
        // thinking on `gemini-live-duplex-1` where server default is `medium`),
        // `interaction.complete` lets background reasoning speak 5-7 s of wrap-up, whereas
        // `interaction.cancel` stops immediately with 0 B audio and still returns final usage
        // on `interaction.cancelled`.
        let control =
            if self.thinking_active { ControlFrame::Cancel } else { ControlFrame::Complete };
        self.end_with_drain(control).await
    }

    async fn suspend_detached(&self) -> Result<bool> {
        match self.protocol.apply(LifecycleEvent::BeginEnd(PendingEnd::Detach)) {
            LifecycleEffect::Proceed => {}
            LifecycleEffect::AlreadyDone => return Ok(true),
            _ => return Ok(false),
        }

        let mut guard = LifecycleSendGuard::new(self);
        match self.send_confirmed_control_frame(&guard, ControlFrame::Disconnect).await {
            Ok(()) => {
                let _ = self.protocol.apply(LifecycleEvent::WriterFlushed);
            }
            Err(err) => {
                let _ = self.protocol.apply(LifecycleEvent::WriterFailed);
                guard.disarm();
                self.shutdown_writer().await;
                return Err(err);
            }
        }
        let outcome = self.protocol.core.lock().detach_outcome();
        guard.disarm();
        self.shutdown_writer().await;
        outcome
    }

    fn is_gracefully_ended(&self) -> bool {
        self.protocol.core.lock().is_gracefully_ended()
    }

    async fn close(&self) -> Result<()> {
        match self.protocol.apply(LifecycleEvent::CloseRequested) {
            LifecycleEffect::SendBestEffort(control) => {
                self.send_control_best_effort(control).await;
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
        // Only `instruction` and `tools` are candidates for mid-session `interaction.update`.
        let mut candidate_cmp = config.clone();
        let active_cmp = active.clone();
        candidate_cmp.instruction = active_cmp.instruction.clone();
        candidate_cmp.tools = active_cmp.tools.clone();
        let non_mutable_changed = candidate_cmp != active_cmp
            || (config.instruction.is_none() && active.instruction.is_some());

        let instruction_changed = active.instruction != config.instruction;
        let tools_empty =
            |tools: &Option<Vec<ToolDefinition>>| tools.as_ref().is_none_or(Vec::is_empty);
        let tools_changed = !(tools_empty(&active.tools) && tools_empty(&config.tools))
            && active.tools != config.tools;

        if !non_mutable_changed && !instruction_changed && !tools_changed {
            *self.active_config.lock() = config;
            return Ok(ContextMutationOutcome::Applied);
        }

        if !self.backend.credential().can_create_interaction() {
            return Err(RealtimeError::config(
                "interaction.update is not permitted on ephemeral auth_token sessions",
            ));
        }

        if non_mutable_changed
            || !self.profile.can_mutate_in_place(
                instruction_changed,
                tools_changed,
                self.thinking_active,
                self.started_with_tools,
            )
        {
            return Ok(ContextMutationOutcome::RequiresResumption(Box::new(config)));
        }

        let system_instruction =
            if instruction_changed { config.instruction.as_deref() } else { None };
        let tools = if tools_changed {
            Some(compile_interactions_tools(config.tools.as_deref())?)
        } else {
            None
        };

        tracing::info!(
            instruction_bytes = config.instruction.as_ref().map_or(0, String::len),
            instruction_changed,
            tools_changed,
            "sending Gemini Live Interactions interaction.update"
        );
        self.send_frame(&ClientFrame::Update { system_instruction, tools }).await?;
        *self.active_config.lock() = config;
        Ok(ContextMutationOutcome::Applied)
    }
}

impl GeminiInteractionsSession {
    async fn end_with_drain(&self, control: ControlFrame) -> Result<bool> {
        match self.protocol.apply(LifecycleEvent::BeginEnd(PendingEnd::Complete)) {
            LifecycleEffect::Proceed => {}
            LifecycleEffect::AlreadyDone => return Ok(true),
            _ => return Ok(false),
        }

        let mut guard = LifecycleSendGuard::new(self);
        match self.send_confirmed_control_frame(&guard, control).await {
            Ok(()) => {
                let _ = self.protocol.apply(LifecycleEvent::WriterFlushed);
            }
            Err(err) => {
                let _ = self.protocol.apply(LifecycleEvent::WriterFailed);
                guard.disarm();
                self.shutdown_writer().await;
                return Err(err);
            }
        }

        // Once the writer has flushed the terminal control frame, wait until
        // `ProtocolCore` reaches `Ended(_)` or `transport_open == false`
        // (either via the active `receive_raw()` reader or by draining directly
        // if no reader holds `self.receiver`).
        let deadline = tokio::time::Instant::now() + self.complete_drain_timeout;

        loop {
            let notified = self.protocol.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.protocol.core.lock().is_drain_done() {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                tracing::debug!(
                    "timed out awaiting terminal usage ack during interaction end drain; closing transport"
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
                        "timed out waiting for active reader during interaction end drain; closing transport"
                    );
                    break;
                }
                Ok(Some(mut rx_guard)) => {
                    let Some(rx) = rx_guard.as_mut() else {
                        break;
                    };
                    while !self.protocol.core.lock().is_drain_done() {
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
                                let expired = is_expired_message(&reason);
                                self.protocol.record_server_close(
                                    DisconnectReason { code, reason },
                                    expired,
                                );
                                *rx_guard = None;
                                break;
                            }
                            Ok(Some(Some(Err(_)) | None)) => {
                                *rx_guard = None;
                                self.protocol.mark_transport_closed();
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

        let _ = self.protocol.apply(LifecycleEvent::DrainTimedOut);
        let outcome = self.protocol.core.lock().complete_outcome();
        guard.disarm();
        self.shutdown_writer().await;
        outcome
    }
}

fn drain_pending_acks(outbound_rx: &mut mpsc::Receiver<OutboundCommand>, reason: &str) {
    while let Ok(pending) = outbound_rx.try_recv() {
        if let Some(ack) = pending.ack {
            let _ = ack.send(Err(RealtimeError::connection(reason)));
        }
    }
}

fn fail_writer_send(
    protocol: &ProtocolCell,
    outbound_rx: &mut mpsc::Receiver<OutboundCommand>,
    ack: Option<oneshot::Sender<Result<()>>>,
    log_msg: &'static str,
) {
    protocol.mark_transport_closed();
    tracing::warn!(error_kind = "ws_send_failed", "{log_msg}");
    if let Some(ack) = ack {
        let _ = ack.send(Err(RealtimeError::connection("WebSocket writer send failed")));
    }
    drain_pending_acks(outbound_rx, "WebSocket writer terminated before send");
}

fn spawn_writer_task(
    mut sink: WsSink,
    mut outbound_rx: mpsc::Receiver<OutboundCommand>,
    cancel_token: CancellationToken,
    protocol: Arc<ProtocolCell>,
    silence_keepalive: Option<KeepaliveInterval>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let (mut keepalive, initial_deadline) = KeepaliveSchedule::start(silence_keepalive);
        let silence_sleep = tokio::time::sleep_until(initial_deadline);
        tokio::pin!(silence_sleep);
        loop {
            if cancel_token.is_cancelled() {
                drain_pending_acks(&mut outbound_rx, "WebSocket writer cancelled before send");
                break;
            }
            tokio::select! {
                _ = cancel_token.cancelled() => {
                    drain_pending_acks(&mut outbound_rx, "WebSocket writer cancelled before send");
                    break;
                }
                cmd = outbound_rx.recv() => {
                    let Some(cmd) = cmd else { break };
                    let should_close = matches!(cmd.message, Message::Close(_));
                    match sink.send(cmd.message).await {
                        Ok(()) => {
                            if cmd.is_audio {
                                keepalive = keepalive.rearm(silence_sleep.as_mut());
                            }
                            if let Some(ack) = cmd.ack {
                                let _ = ack.send(Ok(()));
                            }
                            if should_close {
                                break;
                            }
                        }
                        Err(_error) => {
                            fail_writer_send(
                                &protocol,
                                &mut outbound_rx,
                                cmd.ack,
                                "Gemini Live Interactions WebSocket writer send failed",
                            );
                            break;
                        }
                    }
                }
                () = &mut silence_sleep, if keepalive.is_armed() => {
                    let eligibility = protocol.core.lock().keepalive_eligibility();
                    match eligibility {
                        KeepaliveEligibility::Disarm => {
                            keepalive = KeepaliveSchedule::Disarmed;
                        }
                        KeepaliveEligibility::Defer => {
                            keepalive = keepalive.rearm(silence_sleep.as_mut());
                        }
                        KeepaliveEligibility::Emit => {
                            // Accepted 1-frame TOCTOU window: `protocol.core` is dropped before `.await`
                            // so we never hold the mutex across I/O; a concurrent `complete()` or
                            // `complete_silently()` may emit at most one trailing silence frame before close.
                            match sink.send(Message::Text(zero_pcm_silence_frame().clone())).await {
                                Ok(()) => {
                                    keepalive = keepalive.rearm(silence_sleep.as_mut());
                                }
                                Err(_error) => {
                                    fail_writer_send(
                                        &protocol,
                                        &mut outbound_rx,
                                        None,
                                        "Gemini Live Interactions WebSocket keepalive send failed",
                                    );
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
        protocol.mark_transport_closed();
    })
}

fn is_loopback_url(url: &str) -> bool {
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .is_some_and(|host| matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]"))
}

fn validate_path_segment<'a>(label: &str, value: &'a str) -> Result<&'a str> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.chars().any(|c| {
            matches!(c, '/' | '\\' | '?' | '#' | '%') || c.is_whitespace() || c.is_control()
        })
    {
        return Err(RealtimeError::config(format!(
            "{label} must be a single non-empty URL path segment"
        )));
    }
    Ok(value)
}

fn build_interaction_url(base: &str, segments: &[&str]) -> Result<url::Url> {
    let mut url = url::Url::parse(base).map_err(|e| {
        RealtimeError::config(format!("invalid Live Interactions HTTP base URL: {e}"))
    })?;
    {
        let mut path = url.path_segments_mut().map_err(|()| {
            RealtimeError::config("Live Interactions HTTP base URL cannot be a base")
        })?;
        path.pop_if_empty();
        path.extend(segments);
    }
    Ok(url)
}

fn redact_secret_value<'a>(message: &'a str, secret: &str) -> Cow<'a, str> {
    if secret.is_empty() {
        return Cow::Borrowed(message);
    }
    let encoded = url::form_urlencoded::byte_serialize(secret.as_bytes()).collect::<String>();
    if message.contains(secret) || message.contains(&encoded) {
        Cow::Owned(message.replace(&encoded, "<redacted>").replace(secret, "<redacted>"))
    } else {
        Cow::Borrowed(message)
    }
}

fn interactions_http_client(bypass_proxy: bool) -> Result<&'static reqwest::Client> {
    adk_core::ensure_crypto_provider();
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

async fn create_interaction(
    backend: &GeminiInteractionsBackend,
    body: &CreateInteractionRequest,
) -> Result<String> {
    let response_text =
        backend.send_studio_rest(StudioRestOp::Create, &["interactions"], Some(body)).await?;
    let parsed: WireCreateResponse = serde_json::from_str(&response_text)
        .map_err(|e| RealtimeError::protocol(format!("invalid create interaction JSON: {e}")))?;
    parsed.id.filter(|id| !id.trim().is_empty()).ok_or_else(|| {
        RealtimeError::protocol("POST /interactions response missing non-empty 'id'")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn lifecycle_send_guard_rolls_back_before_enqueue_and_cancels_after_enqueue() {
        // Before enqueue: cancelled call rolls `Ending -> Active`
        // without disconnecting the transport.
        let protocol = Arc::new(ProtocolCell::new(true));
        assert_eq!(
            protocol.apply(LifecycleEvent::BeginEnd(PendingEnd::Complete)),
            LifecycleEffect::Proceed
        );
        let reader_cancel = CancellationToken::new();
        {
            let _guard = LifecycleSendGuard {
                protocol: Arc::clone(&protocol),
                reader_cancel: reader_cancel.clone(),
                armed: true,
            };
        }
        assert!(protocol.core.lock().is_connected());
        assert!(!reader_cancel.is_cancelled());

        // After enqueue: cancelled call moves `Ending -> Ended(Aborted(None))`
        // (never `Active`, never `Detached`) and wakes blocked readers.
        assert_eq!(
            protocol.apply(LifecycleEvent::BeginEnd(PendingEnd::Detach)),
            LifecycleEffect::Proceed
        );
        {
            let guard = LifecycleSendGuard {
                protocol: Arc::clone(&protocol),
                reader_cancel: reader_cancel.clone(),
                armed: true,
            };
            guard.mark_enqueued();
        }
        assert!(!protocol.core.lock().is_connected());
        assert!(!protocol.core.lock().is_gracefully_ended());
        assert!(reader_cancel.is_cancelled());
    }

    #[test]
    fn credential_auto_classification_redaction_and_ws_auth() {
        let api_backend = GeminiInteractionsBackend::studio("AIza-secret-key-999");
        assert!(api_backend.credential().can_create_interaction());
        let api_req = api_backend
            .credential()
            .apply_ws_auth("wss://example.com/v1beta/interactions/live")
            .unwrap();
        assert_eq!(api_req.headers().get("x-goog-api-key").unwrap(), "AIza-secret-key-999");
        assert!(api_req.uri().query().is_none());

        let tok = "auth_tokens/deadbeef0123456789abcdef0123456789abcdef0123456789abcdef01234567";
        let eph_auto = GeminiInteractionsBackend::studio(tok);
        assert!(!eph_auto.credential().can_create_interaction());
        let rendered = format!("{eph_auto:?}");
        assert!(rendered.contains("EphemeralToken(\"<redacted>\")"), "{rendered}");
        assert!(!rendered.contains("deadbeef"), "{rendered}");

        let eph_explicit = GeminiInteractionsBackend::studio_ephemeral(tok);
        assert!(!eph_explicit.credential().can_create_interaction());
        let ws_req = eph_explicit
            .credential()
            .apply_ws_auth("wss://example.com/v1beta/interactions/live?existing=1")
            .unwrap();
        assert!(ws_req.headers().get("x-goog-api-key").is_none());
        let parsed = url::Url::parse(&ws_req.uri().to_string()).unwrap();
        let pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            pairs,
            vec![("existing".to_string(), "1".to_string()), ("auth_token".to_string(), tok.into())]
        );

        let leaked = format!("failed connecting to wss://example.com/live?auth_token={tok}");
        assert!(!eph_explicit.credential().redact_secret(&leaked).contains("deadbeef"));
    }

    #[test]
    fn zero_pcm_silence_frame_is_640_zero_bytes_and_keepalive_validates_floor() {
        let raw = zero_pcm_silence_frame();
        let parsed: Value = serde_json::from_str(raw.as_str()).unwrap();
        assert_eq!(parsed["event_type"], "input.audio.append");
        let b64 = parsed["data"].as_str().unwrap();
        let decoded = base64::engine::general_purpose::STANDARD.decode(b64).unwrap();
        assert_eq!(decoded.len(), 640);
        assert!(decoded.iter().all(|&b| b == 0));

        assert!(matches!(
            KeepaliveInterval::parse_optional(Some(Duration::from_millis(49))),
            Err(RealtimeError::ConfigError(_))
        ));
        assert!(matches!(
            KeepaliveInterval::parse_optional(Some(Duration::from_secs(3601))),
            Err(RealtimeError::ConfigError(_))
        ));
        assert!(matches!(
            KeepaliveInterval::parse_optional(Some(Duration::MAX)),
            Err(RealtimeError::ConfigError(_))
        ));
        assert!(KeepaliveInterval::parse_optional(Some(Duration::from_millis(50))).is_ok());
        assert!(KeepaliveInterval::parse_optional(Some(Duration::from_secs(3600))).is_ok());
        assert!(KeepaliveInterval::parse_optional(None).is_ok());
    }

    #[test]
    fn validate_path_segment_rejects_traversal_and_special_chars() {
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            r"a\..\..\other",
            "a%2fb",
            "a?foo=bar",
            "a#frag",
            " leading",
            "trailing ",
            "a b",
            "a\nb",
            "a\0b",
        ] {
            assert!(
                matches!(validate_path_segment("seg", bad), Err(RealtimeError::ConfigError(_))),
                "expected ConfigError for invalid segment {bad:?}"
            );
        }
        assert_eq!(validate_path_segment("seg", "int_abc-123.v1").unwrap(), "int_abc-123.v1");

        let url = build_interaction_url(
            "https://generativelanguage.googleapis.com/v1beta/",
            &["interactions", "int-1", "auth_tokens", "tok-1"],
        )
        .unwrap();
        assert_eq!(
            url.as_str(),
            "https://generativelanguage.googleapis.com/v1beta/interactions/int-1/auth_tokens/tok-1"
        );
    }

    #[test]
    fn classify_http_error_omits_provider_body_on_token_ops_and_preserves_create_details() {
        let secret = "auth_tokens/deadbeefcafe0123456789";
        let bare = "deadbeefcafe0123456789";
        let body = format!(
            r#"{{"error":{{"code":"not_found","message":"token {secret} ({bare}) already revoked"}}}}"#
        );

        let revoke_404 = StudioRestOp::RevokeAuthToken
            .classify_http_error(reqwest::StatusCode::NOT_FOUND, &body);
        assert!(
            matches!(revoke_404, RealtimeError::ServerError { ref code, .. } if code == "404"),
            "{revoke_404:?}"
        );
        let rendered = revoke_404.to_string();
        assert!(!rendered.contains(bare), "token leaked in error: {rendered}");
        assert!(!rendered.contains("already revoked"), "provider body leaked: {rendered}");

        let revoke_400 = StudioRestOp::RevokeAuthToken
            .classify_http_error(reqwest::StatusCode::BAD_REQUEST, &body);
        assert!(matches!(revoke_400, RealtimeError::ConfigError(_)), "{revoke_400:?}");
        assert!(!revoke_400.to_string().contains(bare));
        assert!(!revoke_400.to_string().contains("already revoked"));

        let create_tok_400 = StudioRestOp::CreateAuthToken
            .classify_http_error(reqwest::StatusCode::BAD_REQUEST, &body);
        assert!(matches!(create_tok_400, RealtimeError::ConfigError(_)), "{create_tok_400:?}");
        assert!(!create_tok_400.to_string().contains(bare));

        let create_tok_500 = StudioRestOp::CreateAuthToken
            .classify_http_error(reqwest::StatusCode::INTERNAL_SERVER_ERROR, &body);
        assert!(
            matches!(create_tok_500, RealtimeError::ServerError { ref code, .. } if code == "500"),
            "{create_tok_500:?}"
        );
        assert!(!create_tok_500.to_string().contains(bare));

        assert!(matches!(
            StudioRestOp::CreateAuthToken
                .classify_http_error(reqwest::StatusCode::NOT_FOUND, &body),
            RealtimeError::InteractionExpired
        ));
        assert!(matches!(
            StudioRestOp::CreateAuthToken
                .classify_http_error(reqwest::StatusCode::UNAUTHORIZED, &body),
            RealtimeError::AuthError(_)
        ));

        let create_400 = StudioRestOp::Create.classify_http_error(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"code":"invalid_argument","message":"unsupported voice"}}"#,
        );
        assert!(matches!(create_400, RealtimeError::ConfigError(_)), "{create_400:?}");
        assert!(create_400.to_string().contains("invalid_argument"));
        assert!(create_400.to_string().contains("unsupported voice"));
    }

    #[test]
    fn classify_http_error_unwraps_array_and_maps_provider_refused_without_leaking_details() {
        let array_spend_cap = r#"[{ "error": { "code": 403, "message": "Spend cap breached for project: projects/360365119564 for service: generativelanguage.googleapis.com. Correlation id: -179666217749682416", "status": "PERMISSION_DENIED" } }]"#;
        let err = StudioRestOp::Create
            .classify_http_error(reqwest::StatusCode::FORBIDDEN, array_spend_cap);
        assert!(
            matches!(
                err,
                RealtimeError::ProviderRefused {
                    code: crate::error::ProviderRefusalCode::SpendCapBreached,
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(err.kind(), "provider_refused");
        let rendered = err.to_string();
        assert!(rendered.contains("spend_cap_breached"), "{rendered}");
        assert!(!rendered.contains("spend ledger"), "{rendered}");
        for leak in ["360365119564", "179666217749682416", "generativelanguage"] {
            assert!(!rendered.contains(leak), "provider detail leaked: {rendered}");
        }

        let obj_spend_cap = r#"{"error":{"code":403,"status":"PERMISSION_DENIED","details":[{"reason":"SPEND_CAP_BREACHED"}]}}"#;
        assert!(matches!(
            StudioRestOp::Create.classify_http_error(reqwest::StatusCode::FORBIDDEN, obj_spend_cap),
            RealtimeError::ProviderRefused {
                code: crate::error::ProviderRefusalCode::SpendCapBreached,
                ..
            }
        ));

        let billing_403 = r#"{"error":{"code":403,"status":"PERMISSION_DENIED","details":[{"reason":"BILLING_DISABLED"}]}}"#;
        assert!(matches!(
            StudioRestOp::Create.classify_http_error(reqwest::StatusCode::FORBIDDEN, billing_403),
            RealtimeError::ProviderRefused {
                code: crate::error::ProviderRefusalCode::BillingDisabled,
                ..
            }
        ));

        let non_spend_403 = r#"[{"error":{"code":403,"message":"API key AIzaSySecretMixedCase12345678901234567 blocked on projects/360365119564","status":"PERMISSION_DENIED","details":[{"reason":"API_KEY_SERVICE_BLOCKED"}]}}]"#;
        let auth_403 =
            StudioRestOp::Create.classify_http_error(reqwest::StatusCode::FORBIDDEN, non_spend_403);
        assert!(matches!(auth_403, RealtimeError::AuthError(_)), "{auth_403:?}");
        let rendered_403 = auth_403.to_string();
        assert!(rendered_403.contains("HTTP 403 Forbidden"), "{rendered_403}");
        assert!(rendered_403.contains("PERMISSION_DENIED"), "{rendered_403}");
        assert!(rendered_403.contains("API_KEY_SERVICE_BLOCKED"), "{rendered_403}");
        for leak in ["AIzaSy", "360365119564", "blocked on"] {
            assert!(!rendered_403.contains(leak), "secret leaked in 403: {rendered_403}");
        }

        let unauth_401 = r#"{"error":{"code":401,"message":"bad key secret123","status":"UNAUTHENTICATED","details":[{"reason":"NOT_ALLOWLISTED"}]}}"#;
        let auth_401 =
            StudioRestOp::Create.classify_http_error(reqwest::StatusCode::UNAUTHORIZED, unauth_401);
        assert!(matches!(auth_401, RealtimeError::AuthError(_)), "{auth_401:?}");
        let rendered_401 = auth_401.to_string();
        assert!(rendered_401.contains("HTTP 401 Unauthorized"), "{rendered_401}");
        assert!(rendered_401.contains("UNAUTHENTICATED"), "{rendered_401}");
        assert!(!rendered_401.contains("NOT_ALLOWLISTED"), "{rendered_401}");
        assert!(!rendered_401.contains("secret123"), "{rendered_401}");

        // Token endpoints must never inspect the body, even on spend-cap 403.
        for op in [StudioRestOp::CreateAuthToken, StudioRestOp::RevokeAuthToken] {
            let tok_err = op.classify_http_error(reqwest::StatusCode::FORBIDDEN, array_spend_cap);
            assert!(matches!(tok_err, RealtimeError::AuthError(_)), "{tok_err:?}");
            assert_eq!(
                tok_err.to_string(),
                "Authentication error: Live Interactions auth rejected (HTTP 403 Forbidden)"
            );
        }

        // Array-wrapped HTTP 400 with integer code falls back to RPC status label,
        // redacts echoed ApiKey values, and bounds oversized payloads.
        let cred = InteractionsCredential::parse("AIzaSyTestKeySecret");
        let long_tail = "x".repeat(400);
        let array_400 = format!(
            r#"[{{"error":{{"code":400,"status":"INVALID_ARGUMENT","message":"bad field AIzaSyTestKeySecret {long_tail}"}}}}]"#
        );
        let err_400 = StudioRestOp::Create.classify_http_error_with_credential(
            reqwest::StatusCode::BAD_REQUEST,
            &array_400,
            Some(&cred),
        );
        assert!(matches!(err_400, RealtimeError::ConfigError(_)), "{err_400:?}");
        let rendered_400 = err_400.to_string();
        assert!(rendered_400.contains("HTTP 400 INVALID_ARGUMENT"), "{rendered_400}");
        assert!(!rendered_400.contains("HTTP 400 400"), "{rendered_400}");
        assert!(!rendered_400.contains("AIzaSyTestKeySecret"), "{rendered_400}");
        assert!(rendered_400.contains("<redacted>"), "{rendered_400}");
        assert!(rendered_400.len() < 360, "expected bounded error message: {}", rendered_400.len());

        // HTTP 400 with API_KEY_INVALID must route to closed AuthError, not ConfigError.
        let api_key_invalid_400 = r#"{"error":{"code":400,"status":"INVALID_ARGUMENT","details":[{"reason":"API_KEY_INVALID"}],"message":"API key not valid: AIzaSyTestKeySecret"}}"#;
        let err_key_400 = StudioRestOp::Create.classify_http_error_with_credential(
            reqwest::StatusCode::BAD_REQUEST,
            api_key_invalid_400,
            Some(&cred),
        );
        assert!(matches!(err_key_400, RealtimeError::AuthError(_)), "{err_key_400:?}");
        let rendered_key_400 = err_key_400.to_string();
        assert!(rendered_key_400.contains("API_KEY_INVALID"), "{rendered_key_400}");
        assert!(!rendered_key_400.contains("AIzaSyTestKeySecret"), "{rendered_key_400}");

        // HTTP 400 error.code echoing a credential must also be redacted and length-bounded.
        let long_code_tail = "z".repeat(200);
        let echoed_code_400 = format!(
            r#"{{"error":{{"code":"BAD_CODE_AIzaSyTestKeySecret_{long_code_tail}","message":"bad request"}}}}"#
        );
        let err_code_400 = StudioRestOp::Create.classify_http_error_with_credential(
            reqwest::StatusCode::BAD_REQUEST,
            &echoed_code_400,
            Some(&cred),
        );
        assert!(matches!(err_code_400, RealtimeError::ConfigError(_)), "{err_code_400:?}");
        let rendered_code_400 = err_code_400.to_string();
        assert!(!rendered_code_400.contains("AIzaSyTestKeySecret"), "{rendered_code_400}");
        assert!(rendered_code_400.contains("<redacted>"), "{rendered_code_400}");
        let code_segment = rendered_code_400
            .split_once("(HTTP 400 ")
            .and_then(|(_, rest)| rest.split_once("):"))
            .map(|(segment, _)| segment)
            .expect("HTTP 400 code segment");
        assert!(
            code_segment.len() <= MAX_PROVIDER_ERROR_CODE_BYTES + 3,
            "expected bounded error.code ({}): {code_segment}",
            code_segment.len()
        );
    }

    #[tokio::test]
    async fn auth_token_endpoints_reject_traversal_before_http() {
        let backend = GeminiInteractionsBackend::studio_with_endpoints(
            "api-key",
            "http://127.0.0.1:1/v1beta",
            "ws://127.0.0.1:1/live",
        );
        for bad in ["", "..", r"a\..\..\other", "a/b", "a%2fb", " id "] {
            assert!(
                matches!(
                    backend.create_auth_token(bad, None).await,
                    Err(RealtimeError::ConfigError(_))
                ),
                "create_auth_token must reject {bad:?}"
            );
            assert!(
                matches!(
                    backend.revoke_auth_token(bad, "tok1").await,
                    Err(RealtimeError::ConfigError(_))
                ),
                "revoke_auth_token must reject interaction_id {bad:?}"
            );
            assert!(
                matches!(
                    backend.revoke_auth_token("int1", bad).await,
                    Err(RealtimeError::ConfigError(_))
                ),
                "revoke_auth_token must reject token {bad:?}"
            );
            assert!(
                matches!(
                    backend.revoke_auth_token("int1", &format!("auth_tokens/{bad}")).await,
                    Err(RealtimeError::ConfigError(_))
                ),
                "revoke_auth_token must reject prefixed token {bad:?}"
            );
        }
    }
}
