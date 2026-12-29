//! Error types for realtime operations.
//!
//! Managed [`crate::runner::RealtimeRunner`] writes add one important piece of
//! information that raw provider errors cannot provide by themselves:
//! [`DeliveryCertainty`]. A [`RealtimeError::WriteFailed`] tells callers whether
//! the managed layer rejected the operation before invoking the raw session or
//! whether provider invocation already occurred and the delivery outcome is
//! therefore indeterminate.
//!
//! This is a retry-safety boundary, not an exactly-once guarantee. Application
//! code should inspect [`RealtimeError::delivery_certainty`] before replaying a
//! failed side-effectful managed write. See `adk-realtime/MANAGED_RECOVERY.md`
//! for the full recovery and replay contract.

use crate::recovery::DeliveryCertainty;
use std::sync::Arc;
use thiserror::Error;

/// Result type for realtime operations.
pub type Result<T> = std::result::Result<T, RealtimeError>;

/// Closed upstream refusal class for [`RealtimeError::ProviderRefused`].
///
/// Separate from [`RealtimeError::SpendRefused`], which represents the local
/// in-process spend ledger refusing to reserve a response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderRefusalCode {
    /// Upstream spend cap blocked the project or service.
    SpendCapBreached,
    /// Upstream billing is disabled for the project.
    BillingDisabled,
    /// Upstream rejected credentials or permissions.
    AuthRejected,
}

impl ProviderRefusalCode {
    /// Returns the stable `snake_case` refusal code.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SpendCapBreached => "spend_cap_breached",
            Self::BillingDisabled => "billing_disabled",
            Self::AuthRejected => "auth_rejected",
        }
    }

    /// True when the refusal deterministically affects every call on the project key.
    pub const fn is_account_wide(self) -> bool {
        matches!(self, Self::SpendCapBreached | Self::BillingDisabled | Self::AuthRejected)
    }
}

impl std::fmt::Display for ProviderRefusalCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Errors that can occur during realtime operations.
#[derive(Error, Debug, Clone)]
pub enum RealtimeError {
    /// WebSocket connection error.
    #[error("WebSocket connection error: {0}")]
    ConnectionError(String),

    /// WebSocket message error.
    #[error("WebSocket message error: {0}")]
    MessageError(String),

    /// Protocol error (malformed provider payloads).
    #[error("Protocol error: {0}")]
    Protocol(String),

    /// Authentication error.
    #[error("Authentication error: {0}")]
    AuthError(String),

    /// Session not connected.
    #[error("Session not connected")]
    NotConnected,

    /// Session already closed.
    #[error("Session already closed")]
    SessionClosed,

    /// Server-side stateful interaction expired or was not found on reconnect.
    #[error("interaction session expired or not found")]
    InteractionExpired,

    /// Context mutation requires turn quiescence (no in-flight tool
    /// call or speech). A precondition refusal, not a transport failure:
    /// nothing was sent and no state changed.
    #[error("context mutation requires turn quiescence (no in-flight tool call or speech)")]
    NotQuiescent,

    /// Invalid configuration.
    #[error("Invalid configuration: {0}")]
    ConfigError(String),

    /// Audio format error.
    #[error("Audio format error: {0}")]
    AudioFormatError(String),

    /// Tool execution error.
    #[error("Tool execution error: {0}")]
    ToolError(String),

    /// An output guardrail blocked the model's text or transcript; the response was
    /// interrupted and the text was not persisted.
    #[error("output blocked by guardrail {guardrail}: {reason}")]
    OutputBlocked {
        /// The guardrail that blocked the text.
        guardrail: String,
        /// Why it blocked, as the guardrail reported.
        reason: String,
    },

    /// The run's spend ledger refused to reserve the next response, so the session ended.
    #[error("spend ledger refused the response: {0}")]
    SpendRefused(String),

    /// Upstream provider refused the request due to account-wide billing,
    /// spend cap, or credential/permission state.
    #[error("provider refused request ({code}): {message}")]
    ProviderRefused {
        /// Closed refusal class safe for readiness endpoints and logs.
        code: ProviderRefusalCode,
        /// Sanitized summary carrying no raw provider body, keys, or project IDs.
        message: String,
    },

    /// Server returned an error.
    #[error("Server error: {code} - {message}")]
    ServerError {
        /// Error code from the server.
        code: String,
        /// Error message from the server.
        message: String,
    },

    /// Timeout waiting for response.
    #[error("Timeout: {0}")]
    Timeout(String),

    /// Serialization/deserialization error.
    #[error("Serialization error: {0}")]
    SerializationError(Arc<serde_json::Error>),

    /// Provider-specific error.
    #[error("Provider error: {0}")]
    ProviderError(String),

    /// Generic IO error.
    #[error("IO error: {0}")]
    IoError(Arc<std::io::Error>),

    /// Opus codec error.
    #[error("Opus codec error: {0}")]
    OpusCodecError(String),

    /// WebRTC error.
    #[error("WebRTC error: {0}")]
    WebRTCError(String),

    /// LiveKit bridge error (legacy string format).
    #[error("LiveKit error: {0}")]
    LiveKitError(String),

    /// Native LiveKit component error.
    #[cfg(feature = "livekit")]
    #[error(transparent)]
    LiveKitNativeError(Arc<crate::livekit::LiveKitError>),

    /// Managed write failure with local provider-invocation certainty.
    ///
    /// - `NotAttempted`: the managed runner rejected the write before invoking
    ///   the raw provider session.
    /// - `Indeterminate`: the raw provider session was invoked, but peer
    ///   acceptance or processing is not known.
    ///
    /// Do not automatically replay side-effectful operations after an
    /// `Indeterminate` result.
    #[error("Write failed ({certainty:?}): {error}")]
    WriteFailed { error: Arc<RealtimeError>, certainty: DeliveryCertainty },
}

impl From<serde_json::Error> for RealtimeError {
    fn from(err: serde_json::Error) -> Self {
        RealtimeError::SerializationError(Arc::new(err))
    }
}

impl From<std::io::Error> for RealtimeError {
    fn from(err: std::io::Error) -> Self {
        RealtimeError::IoError(Arc::new(err))
    }
}

#[cfg(feature = "livekit")]
/// Manually implemented to wrap the inner error, keeping `Result` small on the happy path.
impl From<crate::livekit::LiveKitError> for RealtimeError {
    fn from(err: crate::livekit::LiveKitError) -> Self {
        RealtimeError::LiveKitNativeError(Arc::new(err))
    }
}

impl RealtimeError {
    /// Returns the error's variant as a fixed snake_case name.
    ///
    /// Carries none of the error's message or provider payload, so callers can
    /// safely emit it in structured logs and metrics under payload-redaction
    /// rules (CWE-532).
    ///
    /// # Example
    ///
    /// ```rust
    /// use adk_realtime::RealtimeError;
    ///
    /// let err = RealtimeError::provider("raw upstream body");
    /// assert_eq!(err.kind(), "provider");
    /// ```
    pub fn kind(&self) -> &'static str {
        match self {
            Self::ConnectionError(_) => "connection",
            Self::MessageError(_) => "message",
            Self::Protocol(_) => "protocol",
            Self::AuthError(_) => "auth",
            Self::NotConnected => "not_connected",
            Self::SessionClosed => "session_closed",
            Self::InteractionExpired => "interaction_expired",
            Self::NotQuiescent => "not_quiescent",
            Self::ConfigError(_) => "config",
            Self::AudioFormatError(_) => "audio_format",
            Self::ToolError(_) => "tool",
            Self::OutputBlocked { .. } => "output_blocked",
            Self::SpendRefused(_) => "spend_refused",
            Self::ProviderRefused { .. } => "provider_refused",
            Self::ServerError { .. } => "server",
            Self::Timeout(_) => "timeout",
            Self::SerializationError(_) => "serialization",
            Self::ProviderError(_) => "provider",
            Self::IoError(_) => "io",
            Self::OpusCodecError(_) => "opus_codec",
            Self::WebRTCError(_) => "webrtc",
            Self::LiveKitError(_) => "livekit",
            #[cfg(feature = "livekit")]
            Self::LiveKitNativeError(_) => "livekit_native",
            Self::WriteFailed { .. } => "write_failed",
        }
    }

    /// Create a new connection error.
    pub fn connection<S: Into<String>>(msg: S) -> Self {
        Self::ConnectionError(msg.into())
    }

    /// Create a new server error.
    pub fn server<S: Into<String>>(code: S, message: S) -> Self {
        Self::ServerError { code: code.into(), message: message.into() }
    }

    /// Create a new provider error.
    pub fn provider<S: Into<String>>(msg: S) -> Self {
        Self::ProviderError(msg.into())
    }

    /// Create a new avatar provider error.
    ///
    /// Convenience constructor that prefixes the message with "avatar:"
    /// for clear identification in logs.
    #[cfg(feature = "video-avatar")]
    pub fn avatar<S: Into<String>>(msg: S) -> Self {
        Self::ProviderError(format!("avatar: {}", msg.into()))
    }

    /// Create a new configuration error.
    pub fn config<S: Into<String>>(msg: S) -> Self {
        Self::ConfigError(msg.into())
    }

    /// Create a new protocol error.
    pub fn protocol<S: Into<String>>(msg: S) -> Self {
        Self::Protocol(msg.into())
    }

    /// Create a new audio format error.
    pub fn audio<S: Into<String>>(msg: S) -> Self {
        Self::AudioFormatError(msg.into())
    }

    /// Create a new Opus codec error.
    pub fn opus(msg: impl Into<String>) -> Self {
        Self::OpusCodecError(msg.into())
    }

    /// Create a new WebRTC error.
    pub fn webrtc(msg: impl Into<String>) -> Self {
        Self::WebRTCError(msg.into())
    }

    /// Create a new LiveKit error.
    pub fn livekit(msg: impl Into<String>) -> Self {
        Self::LiveKitError(msg.into())
    }

    /// Create a managed write failure with the supplied delivery certainty.
    ///
    /// Use `NotAttempted` only when the managed layer can prove that it rejected
    /// the operation before raw provider invocation. Once provider invocation
    /// begins, a failed write must be `Indeterminate`.
    pub fn write_failed(err: Arc<RealtimeError>, certainty: DeliveryCertainty) -> Self {
        Self::WriteFailed { error: err, certainty }
    }

    /// Return the delivery certainty carried by a managed write failure.
    ///
    /// Generic/provider errors return `None` because they do not establish
    /// whether the managed write boundary invoked a provider session.
    ///
    /// # Example
    ///
    /// ```rust
    /// use adk_realtime::{DeliveryCertainty, RealtimeError};
    /// use std::sync::Arc;
    ///
    /// let err = RealtimeError::write_failed(
    ///     Arc::new(RealtimeError::connection("transport unavailable")),
    ///     DeliveryCertainty::NotAttempted,
    /// );
    ///
    /// match err.delivery_certainty() {
    ///     Some(DeliveryCertainty::NotAttempted) => {
    ///         // The raw provider session was not invoked by this operation.
    ///     }
    ///     Some(DeliveryCertainty::Indeterminate) => {
    ///         // Do not blindly replay a side-effectful operation.
    ///     }
    ///     None => {
    ///         // This error does not carry managed write certainty.
    ///     }
    ///     _ => {}
    /// }
    /// ```
    pub fn delivery_certainty(&self) -> Option<DeliveryCertainty> {
        match self {
            RealtimeError::WriteFailed { certainty, .. } => Some(*certainty),
            _ => None,
        }
    }

    /// Returns true if this error is a local pre-transport validation refusal
    /// (`ConfigError` or `AudioFormatError`) rejected before touching the wire.
    ///
    /// Because zero bytes reached the provider transport, the managed supervisor
    /// returns [`DeliveryCertainty::NotAttempted`] without triggering failure
    /// recovery or poisoning a healthy session.
    ///
    /// # Example
    ///
    /// ```rust
    /// use adk_realtime::{DeliveryCertainty, RealtimeError};
    /// use std::sync::Arc;
    ///
    /// assert!(RealtimeError::config("unsupported").is_pre_transport_refusal());
    /// assert!(RealtimeError::audio("odd pcm16 length").is_pre_transport_refusal());
    /// assert!(!RealtimeError::connection("reset").is_pre_transport_refusal());
    /// assert!(RealtimeError::write_failed(
    ///     Arc::new(RealtimeError::config("unsupported")),
    ///     DeliveryCertainty::NotAttempted,
    /// ).is_pre_transport_refusal());
    /// ```
    pub fn is_pre_transport_refusal(&self) -> bool {
        match self {
            Self::ConfigError(_) | Self::AudioFormatError(_) => true,
            Self::WriteFailed { error, certainty: DeliveryCertainty::NotAttempted } => {
                error.is_pre_transport_refusal()
            }
            _ => false,
        }
    }

    /// Returns true if this error represents a low-level, conservative transport reset fact
    /// (such as a TCP connection reset, broken pipe, or connection aborted).
    ///
    /// This is a transport-fact predicate ("did the transport actually reset?"), NOT a provider
    /// recovery policy ("should this error cause retry?"). Provider recovery policy belongs in
    /// `RealtimeRecovery::classify` / `classify_attempt_error`.
    ///
    /// # Example
    ///
    /// ```rust
    /// use adk_realtime::RealtimeError;
    ///
    /// let reset_err = RealtimeError::connection("read tcp: connection reset by peer");
    /// assert!(reset_err.is_connection_reset());
    ///
    /// // Non-transport error variants or broad strings return false
    /// let protocol_err = RealtimeError::protocol("connection reset by peer in payload");
    /// assert!(!protocol_err.is_connection_reset());
    /// ```
    pub fn is_connection_reset(&self) -> bool {
        match self {
            RealtimeError::ConnectionError(msg) => {
                let lower = msg.to_lowercase();
                lower.contains("connection reset")
                    || lower.contains("econnreset")
                    || lower.contains("broken pipe")
                    || lower.contains("connection aborted")
                    || lower.contains("econnaborted")
            }
            RealtimeError::IoError(err) => {
                err.kind() == std::io::ErrorKind::ConnectionReset
                    || err.kind() == std::io::ErrorKind::BrokenPipe
                    || err.kind() == std::io::ErrorKind::ConnectionAborted
            }
            RealtimeError::WriteFailed { error, .. } => error.is_connection_reset(),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_connection_reset_classification() {
        // Positive transport reset facts
        let err1 = RealtimeError::ConnectionError("read tcp: connection reset by peer".to_string());
        assert!(err1.is_connection_reset());

        let err2 = RealtimeError::ConnectionError("ECONNRESET occurred".to_string());
        assert!(err2.is_connection_reset());

        let err3 = RealtimeError::ConnectionError("Broken pipe on socket write".to_string());
        assert!(err3.is_connection_reset());

        let err4 = RealtimeError::ConnectionError("connection aborted by host".to_string());
        assert!(err4.is_connection_reset());

        let io_reset = RealtimeError::IoError(Arc::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset",
        )));
        assert!(io_reset.is_connection_reset());

        let io_broken = RealtimeError::IoError(Arc::new(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "pipe",
        )));
        assert!(io_broken.is_connection_reset());

        let io_aborted = RealtimeError::IoError(Arc::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "aborted",
        )));
        assert!(io_aborted.is_connection_reset());

        let write_failed_reset = RealtimeError::write_failed(
            Arc::new(io_reset.clone()),
            DeliveryCertainty::Indeterminate,
        );
        assert!(write_failed_reset.is_connection_reset());

        // Negative cases: Broad phrases or non-transport variants MUST NOT be classified as reset
        let broad_closed =
            RealtimeError::ConnectionError("connection closed gracefully".to_string());
        assert!(!broad_closed.is_connection_reset());

        let broad_recv = RealtimeError::MessageError("receive error on channel".to_string());
        assert!(!broad_recv.is_connection_reset());

        let msg_reset = RealtimeError::MessageError("ECONNRESET occurred".to_string());
        assert!(!msg_reset.is_connection_reset());

        // Protocol & Provider errors must never be classified as transport reset regardless of text
        let protocol_reset_text =
            RealtimeError::Protocol("connection reset by peer in payload".to_string());
        assert!(!protocol_reset_text.is_connection_reset());

        let provider_reset_text =
            RealtimeError::ProviderError("broken pipe on provider stream".to_string());
        assert!(!provider_reset_text.is_connection_reset());

        // Quota / Auth / Config / Setup Rejections
        let quota_err = RealtimeError::ServerError {
            code: "429".into(),
            message: "RESOURCE_EXHAUSTED / Quota exceeded".into(),
        };
        assert!(!quota_err.is_connection_reset());

        let auth_err = RealtimeError::AuthError("401 Unauthorized token expired".into());
        assert!(!auth_err.is_connection_reset());

        let config_err = RealtimeError::ConfigError("invalid parameter in setup".into());
        assert!(!config_err.is_connection_reset());

        let write_failed_config = RealtimeError::write_failed(
            Arc::new(config_err.clone()),
            DeliveryCertainty::NotAttempted,
        );
        assert!(!write_failed_config.is_connection_reset());
    }

    #[cfg(feature = "livekit")]
    #[test]
    fn test_livekit_native_error_conversion() {
        let inner = crate::livekit::LiveKitError::ConfigError("test config error".to_string());

        let realtime_err: crate::error::RealtimeError = inner.into();

        match realtime_err {
            crate::error::RealtimeError::LiveKitNativeError(boxed_err) => {
                assert!(matches!(*boxed_err, crate::livekit::LiveKitError::ConfigError(_)));
                assert_eq!(
                    format!("{}", boxed_err),
                    "LiveKit configuration error: test config error"
                );
            }
            _ => panic!("Expected LiveKitNativeError variant"),
        }
    }

    #[test]
    fn not_quiescent_error_classification() {
        let err = RealtimeError::NotQuiescent;
        assert_eq!(err.kind(), "not_quiescent");
        assert!(err.delivery_certainty().is_none());
        assert!(!err.is_connection_reset());
        assert!(err.to_string().contains("quiescence"), "{err}");
    }

    #[test]
    fn interaction_expired_error_classification() {
        let err = RealtimeError::InteractionExpired;
        assert_eq!(err.kind(), "interaction_expired");
        assert!(err.delivery_certainty().is_none());
        assert!(!err.is_connection_reset());
        assert!(err.to_string().contains("expired"), "{err}");
    }

    #[test]
    fn kind_returns_fixed_variant_names_without_payload() {
        let secret = "secret-payload";
        let serde_err = serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        let io_err = std::io::Error::other(secret);
        let cases: Vec<(RealtimeError, &str)> = vec![
            (RealtimeError::ConnectionError(secret.into()), "connection"),
            (RealtimeError::MessageError(secret.into()), "message"),
            (RealtimeError::Protocol(secret.into()), "protocol"),
            (RealtimeError::AuthError(secret.into()), "auth"),
            (RealtimeError::NotConnected, "not_connected"),
            (RealtimeError::SessionClosed, "session_closed"),
            (RealtimeError::InteractionExpired, "interaction_expired"),
            (RealtimeError::NotQuiescent, "not_quiescent"),
            (RealtimeError::ConfigError(secret.into()), "config"),
            (RealtimeError::AudioFormatError(secret.into()), "audio_format"),
            (RealtimeError::ToolError(secret.into()), "tool"),
            (
                RealtimeError::OutputBlocked { guardrail: secret.into(), reason: secret.into() },
                "output_blocked",
            ),
            (RealtimeError::SpendRefused(secret.into()), "spend_refused"),
            (
                RealtimeError::ProviderRefused {
                    code: ProviderRefusalCode::SpendCapBreached,
                    message: secret.into(),
                },
                "provider_refused",
            ),
            (RealtimeError::ServerError { code: secret.into(), message: secret.into() }, "server"),
            (RealtimeError::Timeout(secret.into()), "timeout"),
            (RealtimeError::from(serde_err), "serialization"),
            (RealtimeError::ProviderError(secret.into()), "provider"),
            (RealtimeError::from(io_err), "io"),
            (RealtimeError::OpusCodecError(secret.into()), "opus_codec"),
            (RealtimeError::WebRTCError(secret.into()), "webrtc"),
            (RealtimeError::LiveKitError(secret.into()), "livekit"),
            (
                RealtimeError::write_failed(
                    Arc::new(RealtimeError::ProviderError(secret.into())),
                    DeliveryCertainty::Indeterminate,
                ),
                "write_failed",
            ),
        ];

        for (err, expected) in cases {
            let kind = err.kind();
            assert_eq!(kind, expected);
            assert!(!kind.contains(secret));
        }

        #[cfg(feature = "livekit")]
        {
            let native: RealtimeError =
                crate::livekit::LiveKitError::ConfigError(secret.into()).into();
            assert_eq!(native.kind(), "livekit_native");
            assert!(!native.kind().contains(secret));
        }
    }

    #[test]
    fn pre_transport_refusal_classification() {
        assert!(RealtimeError::config("bad").is_pre_transport_refusal());
        assert!(RealtimeError::audio("odd").is_pre_transport_refusal());
        assert!(
            RealtimeError::write_failed(
                Arc::new(RealtimeError::config("bad")),
                DeliveryCertainty::NotAttempted,
            )
            .is_pre_transport_refusal()
        );
        assert!(
            !RealtimeError::write_failed(
                Arc::new(RealtimeError::config("bad")),
                DeliveryCertainty::Indeterminate,
            )
            .is_pre_transport_refusal()
        );
        assert!(!RealtimeError::connection("reset").is_pre_transport_refusal());
        assert!(!RealtimeError::NotQuiescent.is_pre_transport_refusal());
        assert!(!RealtimeError::InteractionExpired.is_pre_transport_refusal());
        assert!(!RealtimeError::protocol("bad json").is_pre_transport_refusal());
        assert!(!RealtimeError::AuthError("401".into()).is_pre_transport_refusal());
    }
}
