//! Typed `serde` wire DTOs and frame parsers for Gemini Live Interactions (`v1beta`).
//!
//! Centralizes all JSON serialization and deserialization for `POST /v1beta/interactions`
//! and `wss://generativelanguage.googleapis.com/v1beta/interactions/live` without
//! `tokio` or network I/O dependencies.

use std::borrow::Cow;
use std::time::Duration;

use adk_core::{SchemaAdapter, SchemaCache};
use adk_gemini::provider_error::{
    ClassifiedGoogleError, GoogleErrorReason, GoogleRpcStatus, ProviderRefusalKind,
};
use adk_gemini::schema_adapter::GeminiSchemaAdapter;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{
    EndOfSpeechSensitivity, RealtimeConfig, StartOfSpeechSensitivity, ToolDefinition, VadMode,
};
use crate::error::{RealtimeError, Result};
use crate::events::{ErrorInfo, ModalityTokenCount, Usage};
use crate::recovery::supervisor::parse_duration_string;

use super::super::normalize_model_id;

/// Closed model capability profile for Gemini Live Interactions.
///
/// Encloses model-specific validation, thinking-default, mid-session input,
/// mutation, and keepalive rules in one algebraic sum type parsed once at
/// model/session construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractionsModelProfile {
    /// `models/gemini-live-1` (turn-based GA Live Interactions).
    Live1,
    /// `models/gemini-live-duplex-1` (full-duplex continuous-audio Live Interactions).
    LiveDuplex1,
    /// Forward-compatible fallback for unrecognized or future Live Interactions models.
    Other,
}

impl InteractionsModelProfile {
    /// Classify a bare (`"gemini-live-duplex-1"`) or resource-prefixed
    /// (`"models/gemini-live-duplex-1"`) model identifier once at construction.
    pub fn from_model_id(model_id: &str) -> Self {
        let bare = model_id
            .strip_prefix("models/")
            .or_else(|| model_id.rsplit_once("/models/").map(|(_, name)| name))
            .unwrap_or(model_id);
        match bare {
            "gemini-live-1" => Self::Live1,
            "gemini-live-duplex-1" => Self::LiveDuplex1,
            _ => Self::Other,
        }
    }

    /// Parse and validate `config.extra.thinking_level` for this model profile.
    ///
    /// Returns `(wire_thinking_level, thinking_active)`:
    /// - On [`Self::LiveDuplex1`], `"minimal"` is rejected with [`RealtimeError::ConfigError`]
    ///   and omitting `thinking_level` defaults server-side to `"medium"` (`thinking_active == true`).
    /// - On [`Self::Live1`] and [`Self::Other`], omitting `thinking_level` defaults to
    ///   `"minimal"` (`thinking_active == false`).
    pub fn resolve_thinking(&self, config: &RealtimeConfig) -> Result<(Option<String>, bool)> {
        let Some(raw) = config.extra.as_ref().and_then(|extra| extra.get("thinking_level")) else {
            return Ok((None, matches!(self, Self::LiveDuplex1)));
        };
        let Some(text) = raw.as_str() else {
            return Err(RealtimeError::config("extra.thinking_level must be a string"));
        };
        let lower = text.trim().to_ascii_lowercase();
        match lower.as_str() {
            "minimal" => {
                if matches!(self, Self::LiveDuplex1) {
                    return Err(RealtimeError::config(
                        "gemini-live-duplex-1 does not support thinking_level 'minimal'; omit thinking_level (defaults to 'medium') or use low, medium, or high",
                    ));
                }
                Ok((Some(lower), false))
            }
            "low" | "medium" | "high" => Ok((Some(lower), true)),
            other => Err(RealtimeError::config(format!(
                "unsupported thinking_level '{other}'; expected minimal, low, medium, or high"
            ))),
        }
    }

    /// Parse and validate all profile-governed configuration invariants once
    /// ("Parse, Don't Validate"), returning typed proof witnesses consumed
    /// directly by [`build_create_request_dto`].
    pub(super) fn parse_config(&self, config: &RealtimeConfig) -> Result<ParsedProfileConfig> {
        if config.affective_dialog == Some(true) {
            return Err(RealtimeError::config(
                "Live Interactions does not support affective_dialog; omit affective_dialog or set it to false",
            ));
        }
        let store = StoreDisabled::parse(config.extra.as_ref())?;
        let (thinking_level, thinking_active) = self.resolve_thinking(config)?;
        let audio_config = self.parse_audio_config(config)?;
        Ok(ParsedProfileConfig { store, thinking_level, thinking_active, audio_config })
    }

    fn parse_audio_config(&self, config: &RealtimeConfig) -> Result<AudioConfig> {
        let Some(vad) = &config.turn_detection else {
            return Ok(AudioConfig::auto_default());
        };
        match vad.mode {
            VadMode::None => {
                if matches!(self, Self::LiveDuplex1) {
                    return Err(RealtimeError::config(
                        "gemini-live-duplex-1 does not support manual VAD (VadMode::None); use automatic server VAD",
                    ));
                }
                if vad.start_of_speech_sensitivity.is_some()
                    || vad.end_of_speech_sensitivity.is_some()
                    || vad.prefix_padding_ms.is_some()
                    || vad.silence_duration_ms.is_some()
                {
                    return Err(RealtimeError::config(
                        "manual VAD (VadMode::None) cannot be combined with automatic VAD tuning fields",
                    ));
                }
                Ok(AudioConfig {
                    input_stream: "audio/pcm;rate=16000",
                    vad_mode: "manual",
                    start_of_speech_sensitivity: None,
                    end_of_speech_sensitivity: None,
                    prefix_padding_ms: None,
                    silence_duration_ms: None,
                })
            }
            VadMode::ServerVad | VadMode::SemanticVad => Ok(AudioConfig {
                input_stream: "audio/pcm;rate=16000",
                vad_mode: "auto",
                start_of_speech_sensitivity: vad.start_of_speech_sensitivity.map(|s| match s {
                    StartOfSpeechSensitivity::High => "high",
                    StartOfSpeechSensitivity::Low => "low",
                }),
                end_of_speech_sensitivity: vad.end_of_speech_sensitivity.map(|s| match s {
                    EndOfSpeechSensitivity::High => "high",
                    EndOfSpeechSensitivity::Low => "low",
                }),
                prefix_padding_ms: vad.prefix_padding_ms,
                silence_duration_ms: vad.silence_duration_ms,
            }),
        }
    }

    /// Validate a [`RealtimeConfig`] against this model profile's Live Interactions rules.
    pub fn validate_config(&self, config: &RealtimeConfig) -> Result<()> {
        self.parse_config(config).map(|_| ())
    }

    /// Whether this model permits mid-session discrete `input` WebSocket turns
    /// (`send_text` / `ClientEvent::Message`).
    ///
    /// [`Self::LiveDuplex1`] rejects mid-session discrete `input` turns (create-time
    /// `extra.input` + `input_mode: "silent"` remains supported).
    pub const fn supports_mid_session_input(self) -> bool {
        !matches!(self, Self::LiveDuplex1)
    }

    /// Default direct-WebSocket zero-PCM silence keepalive interval for this model.
    pub const fn default_silence_keepalive(self) -> Option<Duration> {
        match self {
            Self::LiveDuplex1 => Some(Duration::from_millis(200)),
            Self::Live1 | Self::Other => None,
        }
    }

    /// Whether an API-key session can apply the requested instruction/tool edit
    /// in place via `interaction.update` rather than requiring session resumption.
    pub const fn can_mutate_in_place(
        self,
        instruction_changed: bool,
        tools_changed: bool,
        thinking_active: bool,
        started_with_tools: bool,
    ) -> bool {
        if matches!(self, Self::LiveDuplex1) && instruction_changed {
            return false;
        }
        if thinking_active && !started_with_tools && tools_changed {
            return false;
        }
        true
    }
}

/// Zero-payload outbound session-lifecycle control frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ControlFrame {
    Complete,
    Cancel,
    Disconnect,
}

impl ControlFrame {
    pub(super) const fn event_type(self) -> &'static str {
        match self {
            Self::Complete => "interaction.complete",
            Self::Cancel => "interaction.cancel",
            Self::Disconnect => "interaction.disconnect",
        }
    }

    pub(super) const fn as_client_frame(self) -> ClientFrame<'static> {
        match self {
            Self::Complete => ClientFrame::Complete,
            Self::Cancel => ClientFrame::Cancel,
            Self::Disconnect => ClientFrame::Disconnect,
        }
    }
}

/// Proof witness that Live Interactions persistence is disabled (`store: false`).
///
/// Cardinality 1: makes `store: true` unrepresentable on [`CreateInteractionRequest`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct StoreDisabled;

impl Serialize for StoreDisabled {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_bool(false)
    }
}

impl StoreDisabled {
    pub(super) fn parse(extra: Option<&Value>) -> Result<Self> {
        match extra.and_then(|e| e.get("store")) {
            None | Some(Value::Bool(false)) => Ok(Self),
            Some(Value::Bool(true)) => Err(RealtimeError::config(
                "Live Interactions does not support store: true; omit store or set it to false",
            )),
            Some(_) => Err(RealtimeError::config("extra.store must be a boolean")),
        }
    }
}

/// Create-time seeded input paired with its delivery mode (default `"silent"`).
///
/// Eliminates the illegal `(input: None, input_mode: Some(_))` product state.
#[derive(Debug, Serialize)]
pub(super) struct SeededInput {
    pub input: Value,
    pub input_mode: String,
}

impl SeededInput {
    pub(super) fn parse(extra: Option<&Value>) -> Option<Self> {
        let extra = extra?;
        let seeded = extra.get("input")?;
        let mode = extra.get("input_mode").and_then(Value::as_str).unwrap_or("silent");
        Some(Self { input: seeded.clone(), input_mode: mode.to_string() })
    }
}

/// Validated profile-governed configuration witnesses produced once by
/// [`InteractionsModelProfile::parse_config`].
#[derive(Debug)]
pub(super) struct ParsedProfileConfig {
    pub store: StoreDisabled,
    pub thinking_level: Option<String>,
    pub thinking_active: bool,
    pub audio_config: AudioConfig,
}

/// Outbound `POST /v1beta/interactions` request body.
#[derive(Debug, Serialize)]
pub(super) struct CreateInteractionRequest {
    pub model: String,
    pub store: StoreDisabled,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_instruction: Option<String>,
    #[serde(flatten)]
    pub seeded_input: Option<SeededInput>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<InteractionTool>,
    pub generation_config: GenerationConfig,
}

/// Draft 2020-12 function tool declaration for Live Interactions.
///
/// Intentionally omits legacy `behavior`: Live Interactions rejects
/// `tools[].behavior` with HTTP 400 (`#4209` Q1).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct InteractionTool {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub parameters: Value,
}

/// Single entry inside `generation_config.speech_config` (`[SpeechConfigEntry; 1]`).
#[derive(Debug, Serialize)]
pub(super) struct SpeechConfigEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

/// Audio input stream and VAD configuration (`activity_handling` omitted per `#4209` Q2).
#[derive(Debug, Serialize)]
pub(super) struct AudioConfig {
    pub input_stream: &'static str,
    pub vad_mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_of_speech_sensitivity: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_of_speech_sensitivity: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefix_padding_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub silence_duration_ms: Option<u32>,
}

impl AudioConfig {
    const fn auto_default() -> Self {
        Self {
            input_stream: "audio/pcm;rate=16000",
            vad_mode: "auto",
            start_of_speech_sensitivity: None,
            end_of_speech_sensitivity: None,
            prefix_padding_ms: None,
            silence_duration_ms: None,
        }
    }

    pub(super) fn is_manual(&self) -> bool {
        self.vad_mode == "manual"
    }
}

/// Bilingual input transcription language pinning and custom vocabulary (`#4209` Q2).
#[derive(Debug, Default, Serialize)]
pub(super) struct WireTranscriptionConfig {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub language_codes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub custom_vocabulary: Vec<String>,
}

/// Generation settings for `POST /v1beta/interactions`.
///
/// Enforces `speech_config: Option<[SpeechConfigEntry; 1]>` at compile time
/// (flat object forms fail with HTTP 400 on live Studio) and omits unsupported
/// `enable_affective_dialog`.
#[derive(Debug, Serialize)]
pub(super) struct GenerationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speech_config: Option<[SpeechConfigEntry; 1]>,
    pub audio_config: AudioConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcription_config: Option<WireTranscriptionConfig>,
}

/// Individual user content item inside an outbound `input` WebSocket frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type")]
pub(super) enum InputPart<'a> {
    #[serde(rename = "text")]
    Text { text: &'a str },
    #[serde(rename = "image")]
    Image { mime_type: &'a str, data: Cow<'a, str> },
}

/// Strongly-typed client-to-server WebSocket frames on `/v1beta/interactions/live`.
#[derive(Debug, Serialize)]
#[serde(tag = "event_type")]
pub(super) enum ClientFrame<'a> {
    #[serde(rename = "interaction.connect")]
    Connect {
        /// Live Interactions `interaction.connect` uses `"id"` (not `"interaction_id"`).
        id: &'a str,
    },
    #[serde(rename = "input.audio.append")]
    AudioAppend { data: &'a str },
    #[serde(rename = "input.video.append")]
    VideoAppend { mime_type: &'a str, data: &'a str },
    #[serde(rename = "input")]
    Input { content: Vec<InputPart<'a>> },
    /// Intentionally omits `scheduling` (Live Interactions rejects
    /// `function_result.scheduling` with WS 1007).
    #[serde(rename = "function_result")]
    FunctionResult { call_id: &'a str, name: &'a str, is_error: bool, result: &'a Value },
    #[serde(rename = "input.audio.activity_start")]
    ActivityStart,
    #[serde(rename = "input.audio.activity_end")]
    ActivityEnd,
    #[serde(rename = "input.audio.stop")]
    AudioStop,
    #[serde(rename = "interaction.update")]
    Update {
        #[serde(skip_serializing_if = "Option::is_none")]
        system_instruction: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tools: Option<Vec<InteractionTool>>,
    },
    #[serde(rename = "interaction.complete")]
    Complete,
    #[serde(rename = "interaction.cancel")]
    Cancel,
    #[serde(rename = "interaction.disconnect")]
    Disconnect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ServerTerminalKind {
    Completed,
    Cancelled,
}

/// Structured error payload decoded from an inbound `"error"` frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WireError {
    pub code: String,
    pub message: String,
    status: Option<String>,
    classified: ClassifiedGoogleError,
}

pub(super) fn refusal_to_realtime_error(
    classified: ClassifiedGoogleError,
    context: &str,
) -> Option<RealtimeError> {
    let label = classified.sanitized_label();
    match classified.refusal? {
        ProviderRefusalKind::SpendCapBreached => Some(RealtimeError::ProviderRefused {
            code: crate::error::ProviderRefusalCode::SpendCapBreached,
            message: format!("Live Interactions {context} ({label})"),
        }),
        ProviderRefusalKind::BillingDisabled => Some(RealtimeError::ProviderRefused {
            code: crate::error::ProviderRefusalCode::BillingDisabled,
            message: format!("Live Interactions {context} ({label})"),
        }),
        ProviderRefusalKind::AuthRejected => Some(RealtimeError::AuthError(format!(
            "Live Interactions auth rejected ({context}; {label})"
        ))),
    }
}

impl WireError {
    #[cfg(test)]
    fn from_code_and_message(code: impl Into<String>, message: impl Into<String>) -> Self {
        let code = code.into();
        let message = message.into();
        let classified = ClassifiedGoogleError::classify_code_and_message(&code, &message);
        Self { code, message, status: None, classified }
    }

    fn from_frame_value(value: &Value) -> Self {
        fn is_valid_code(v: &&Value) -> bool {
            v.as_str().is_some_and(|s| !s.trim().is_empty()) || v.is_u64() || v.is_i64()
        }
        fn non_blank_str(v: &Value) -> Option<&str> {
            v.as_str().filter(|s| !s.trim().is_empty())
        }

        let inner = value.get("error").and_then(Value::as_object);

        let inner_code = inner.and_then(|obj| obj.get("code")).filter(is_valid_code);
        let raw_code = inner_code.or_else(|| value.get("code").filter(is_valid_code));
        let inner_code_str = inner_code.and_then(Value::as_str).map(str::trim);
        let inner_status =
            inner.and_then(|obj| obj.get("status")).and_then(non_blank_str).map(str::trim);
        let outer_status = value.get("status").and_then(non_blank_str).map(str::trim);
        let status = inner_status.or(outer_status);
        let message = inner
            .and_then(|obj| obj.get("message"))
            .and_then(non_blank_str)
            .or_else(|| value.get("message").and_then(non_blank_str));
        let detail_reason = inner
            .and_then(|obj| obj.get("details"))
            .and_then(Value::as_array)
            .and_then(|arr| GoogleErrorReason::select_from_details(arr))
            .or_else(|| {
                value
                    .get("details")
                    .and_then(Value::as_array)
                    .and_then(|arr| GoogleErrorReason::select_from_details(arr))
            });

        let code_str = raw_code.and_then(Value::as_str).map(str::trim);
        let code_http_status = raw_code
            .and_then(|v| {
                v.as_u64().and_then(|n| u16::try_from(n).ok()).or_else(|| {
                    code_str
                        .filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
                        .and_then(|s| s.parse::<u16>().ok())
                })
            })
            .filter(|&n| (100..=599).contains(&n));
        let numeric_code = raw_code.and_then(|v| {
            v.as_u64().map(|n| n.to_string()).or_else(|| v.as_i64().map(|n| n.to_string()))
        });
        let code_reason = code_str.and_then(GoogleErrorReason::parse);
        let resolved_reason = match (detail_reason, code_reason) {
            (Some(detail), Some(code_r)) => Some(detail.higher_precedence(code_r)),
            (detail, code_r) => detail.or(code_r),
        };
        let inner_parsed_status = inner_status.and_then(GoogleRpcStatus::parse);
        let parsed_status =
            inner_parsed_status.or_else(|| outer_status.and_then(GoogleRpcStatus::parse));
        let rpc_status = inner_parsed_status
            .or_else(|| inner_code_str.and_then(GoogleRpcStatus::parse))
            .or(parsed_status)
            .or_else(|| code_str.and_then(GoogleRpcStatus::parse));
        let raw_status = rpc_status.map(GoogleRpcStatus::as_str);
        let raw_reason = resolved_reason.map(GoogleErrorReason::as_str).or(code_str);
        let message_text = message.unwrap_or("provider error").to_owned();
        let classified = ClassifiedGoogleError::classify_parts(
            code_http_status,
            raw_status,
            raw_reason,
            Some(&message_text),
        );
        let code = match (code_str, numeric_code, parsed_status) {
            (_, _, Some(st)) if code_http_status.is_some() => st.as_str().to_owned(),
            (Some(s), _, _) => {
                GoogleRpcStatus::parse(s).map_or_else(|| s.to_owned(), |st| st.as_str().to_owned())
            }
            (None, _, Some(st)) => st.as_str().to_owned(),
            (None, Some(n), _) => n,
            (None, None, None) => "unknown".to_owned(),
        };
        Self { code, message: message_text, status: status.map(str::to_owned), classified }
    }

    pub(super) fn is_expired(&self) -> bool {
        self.classified.rpc_status == Some(GoogleRpcStatus::NotFound)
            || is_expired_wire_error(&self.code, self.status.as_deref(), &self.message)
    }

    pub(super) fn into_realtime_error(self) -> RealtimeError {
        if self.is_expired() {
            return RealtimeError::InteractionExpired;
        }
        if let Some(err) = refusal_to_realtime_error(self.classified, "error") {
            return err;
        }
        RealtimeError::server(self.code, self.message)
    }

    pub(super) fn into_error_info(self) -> ErrorInfo {
        match refusal_to_realtime_error(self.classified, "error") {
            Some(RealtimeError::ProviderRefused { code, message }) => ErrorInfo {
                error_type: "provider_refused".to_owned(),
                code: Some(code.as_str().to_owned()),
                message,
                param: None,
            },
            Some(RealtimeError::AuthError(message)) => ErrorInfo {
                error_type: "auth".to_owned(),
                code: Some(ProviderRefusalKind::AuthRejected.as_str().to_owned()),
                message,
                param: None,
            },
            Some(other) => {
                let kind = other.kind().to_owned();
                ErrorInfo {
                    error_type: kind.clone(),
                    code: Some(kind),
                    message: other.to_string(),
                    param: None,
                }
            }
            None => ErrorInfo {
                error_type: self.code.clone(),
                code: Some(self.code),
                message: self.message,
                param: None,
            },
        }
    }
}

/// Audio chunk payload on [`ServerFrame::AudioAppend`].
///
/// Keeps JSON parsing and base64 decoding outside [`super::protocol::ProtocolCore`]'s
/// lock while remaining loss-free if an early suppression hint ever races a
/// pre-enqueue `Claimed -> Active` guard rollback.
#[derive(Debug)]
pub(super) enum AudioPayload {
    Empty,
    Deferred(String),
    Decoded(Result<Vec<u8>>),
}

impl AudioPayload {
    pub(super) fn into_bytes(self) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Empty => Ok(None),
            Self::Deferred(b64) => decode_audio_base64(&b64).map(Some),
            Self::Decoded(res) => res.map(Some),
        }
    }
}

/// Parsed server-to-client WebSocket frame on `/v1beta/interactions/live`.
#[derive(Debug)]
pub(super) enum ServerFrame {
    Connected(Value),
    AudioStart {
        stream_id: String,
    },
    AudioAppend {
        stream_id: Option<String>,
        payload: AudioPayload,
    },
    AudioStop {
        stream_id: Option<String>,
    },
    OutputInterrupted,
    TranscriptStart {
        transcript_id: Option<String>,
        source: Option<String>,
    },
    TranscriptDelta {
        transcript_id: Option<String>,
        source: Option<String>,
        text: Option<String>,
        transcription_type: Option<String>,
    },
    TranscriptStop {
        transcript_id: Option<String>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: Value,
    },
    StatusUpdate {
        status: Option<String>,
        usage: Option<Usage>,
    },
    UsageUpdate {
        usage: Option<Usage>,
    },
    RequiresReconnection {
        time_left: Option<String>,
        rotation_window: Option<Duration>,
    },
    Terminal {
        kind: ServerTerminalKind,
        usage: Option<Usage>,
    },
    Error(WireError),
    /// Forward-compatible sink for `step.*`, frames without `event_type`, and future events.
    Ignored,
}

#[derive(Debug, Default, Deserialize)]
struct WireAudioFrame {
    stream_id: Option<String>,
    data: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct WireTranscriptFrame {
    transcript_id: Option<String>,
    source: Option<String>,
    text: Option<String>,
    transcription_type: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct WireFunctionCall {
    call_id: Option<String>,
    name: Option<String>,
    arguments: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
struct WireStatusUpdate {
    status: Option<String>,
    usage: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
struct WireTerminal {
    usage: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
struct WireReconnect {
    time_left: Option<String>,
    #[serde(rename = "timeLeft")]
    time_left_camel: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct WireModalityTokens {
    modality: Option<String>,
    tokens: Option<u32>,
    token_count: Option<u32>,
    #[serde(rename = "tokenCount")]
    token_count_camel: Option<u32>,
}

impl WireModalityTokens {
    fn into_modality_count(self) -> Option<ModalityTokenCount> {
        let token_count = self.tokens.or(self.token_count).or(self.token_count_camel);
        if self.modality.is_some() || token_count.is_some() {
            Some(ModalityTokenCount { modality: self.modality, token_count })
        } else {
            None
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct WireUsage {
    total_input_tokens: Option<u32>,
    input_tokens: Option<u32>,
    prompt_token_count: Option<u32>,

    total_output_tokens: Option<u32>,
    output_tokens: Option<u32>,
    response_token_count: Option<u32>,

    total_tokens: Option<u32>,
    total_token_count: Option<u32>,

    total_cached_tokens: Option<u32>,
    cached_tokens: Option<u32>,
    cached_content_token_count: Option<u32>,

    total_thought_tokens: Option<u32>,
    thought_tokens: Option<u32>,
    thoughts_token_count: Option<u32>,

    total_tool_use_tokens: Option<u32>,
    tool_use_prompt_token_count: Option<u32>,

    input_tokens_by_modality: Option<Vec<WireModalityTokens>>,
    output_tokens_by_modality: Option<Vec<WireModalityTokens>>,
    cached_tokens_by_modality: Option<Vec<WireModalityTokens>>,

    total_audio_seconds: Option<u32>,
    audio_seconds: Option<u32>,
    total_audio_video_seconds: Option<u32>,
    audio_video_seconds: Option<u32>,
}

impl WireUsage {
    fn convert_modalities(
        entries: Option<Vec<WireModalityTokens>>,
    ) -> Option<Vec<ModalityTokenCount>> {
        let parsed: Vec<ModalityTokenCount> =
            entries?.into_iter().filter_map(WireModalityTokens::into_modality_count).collect();
        (!parsed.is_empty()).then_some(parsed)
    }

    fn into_usage(self, cumulative: bool) -> Option<Usage> {
        let prompt_token_count =
            self.total_input_tokens.or(self.input_tokens).or(self.prompt_token_count);
        let response_token_count =
            self.total_output_tokens.or(self.output_tokens).or(self.response_token_count);
        let total_token_count = self.total_tokens.or(self.total_token_count);
        let cached_content_token_count =
            self.total_cached_tokens.or(self.cached_tokens).or(self.cached_content_token_count);
        let thoughts_token_count =
            self.total_thought_tokens.or(self.thought_tokens).or(self.thoughts_token_count);
        let tool_use_prompt_token_count =
            self.total_tool_use_tokens.or(self.tool_use_prompt_token_count);
        let audio_seconds = self.total_audio_seconds.or(self.audio_seconds);
        let audio_video_seconds = self.total_audio_video_seconds.or(self.audio_video_seconds);

        if prompt_token_count.is_none()
            && response_token_count.is_none()
            && total_token_count.is_none()
            && audio_seconds.is_none()
            && audio_video_seconds.is_none()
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
            prompt_tokens_details: Self::convert_modalities(self.input_tokens_by_modality),
            response_tokens_details: Self::convert_modalities(self.output_tokens_by_modality),
            cache_tokens_details: Self::convert_modalities(self.cached_tokens_by_modality),
            tool_use_prompt_tokens_details: None,
            audio_seconds,
            audio_video_seconds,
            cumulative,
        })
    }
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct WireCreateResponse {
    pub id: Option<String>,
}

/// Request body for `POST /v1beta/interactions/{id}/auth_tokens`.
#[derive(Debug, Serialize)]
pub(super) struct CreateAuthTokenRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expire_time: Option<&'a str>,
}

/// Response body for `POST /v1beta/interactions/{id}/auth_tokens`.
#[derive(Debug, Default, Deserialize)]
pub(super) struct WireAuthTokenResponse {
    pub name: Option<String>,
    pub token: Option<String>,
    pub auth_token: Option<String>,
}

impl WireAuthTokenResponse {
    pub(super) fn into_token(self) -> Option<String> {
        self.name.or(self.token).or(self.auth_token).filter(|value| !value.trim().is_empty())
    }
}

impl ServerFrame {
    pub(super) fn parse(raw: &str) -> Result<Self> {
        let value: Value = serde_json::from_str(raw)
            .map_err(|e| RealtimeError::protocol(format!("invalid JSON frame: {e}")))?;
        Self::from_value(value)
    }

    /// Decode base64 audio payloads outside [`super::protocol::ProtocolCore`]'s
    /// lock unless monotonic output suppression is already active.
    pub(super) fn decode_outside_lock(self, skip_audio_decode: bool) -> Self {
        match self {
            Self::AudioAppend { stream_id, payload: AudioPayload::Deferred(b64) }
                if !skip_audio_decode =>
            {
                Self::AudioAppend {
                    stream_id,
                    payload: AudioPayload::Decoded(decode_audio_base64(&b64)),
                }
            }
            other => other,
        }
    }

    pub(super) fn from_value(value: Value) -> Result<Self> {
        let Some(event_type) = value.get("event_type").and_then(Value::as_str) else {
            return Ok(Self::Ignored);
        };

        match event_type {
            "interaction.connected" | "interaction.created" => Ok(Self::Connected(value)),

            "output.audio.start" => {
                let parsed: WireAudioFrame = serde_json::from_value(value).map_err(|e| {
                    RealtimeError::protocol(format!("invalid output.audio.start frame: {e}"))
                })?;
                Ok(Self::AudioStart { stream_id: parsed.stream_id.unwrap_or_default() })
            }

            "output.audio.append" => {
                let parsed: WireAudioFrame = serde_json::from_value(value).map_err(|e| {
                    RealtimeError::protocol(format!("invalid output.audio.append frame: {e}"))
                })?;
                let payload = match parsed.data {
                    Some(b64) => AudioPayload::Deferred(b64),
                    None => AudioPayload::Empty,
                };
                Ok(Self::AudioAppend { stream_id: parsed.stream_id, payload })
            }

            "output.audio.stop" => {
                let parsed: WireAudioFrame = serde_json::from_value(value).map_err(|e| {
                    RealtimeError::protocol(format!("invalid output.audio.stop frame: {e}"))
                })?;
                Ok(Self::AudioStop { stream_id: parsed.stream_id })
            }

            "output.interrupted" => Ok(Self::OutputInterrupted),

            "output.transcript.start" => {
                let parsed: WireTranscriptFrame = serde_json::from_value(value).map_err(|e| {
                    RealtimeError::protocol(format!("invalid output.transcript.start frame: {e}"))
                })?;
                Ok(Self::TranscriptStart {
                    transcript_id: parsed.transcript_id,
                    source: parsed.source,
                })
            }

            "output.transcript.delta" => {
                let parsed: WireTranscriptFrame = serde_json::from_value(value).map_err(|e| {
                    RealtimeError::protocol(format!("invalid output.transcript.delta frame: {e}"))
                })?;
                Ok(Self::TranscriptDelta {
                    transcript_id: parsed.transcript_id,
                    source: parsed.source,
                    text: parsed.text,
                    transcription_type: parsed.transcription_type,
                })
            }

            "output.transcript.stop" => {
                let parsed: WireTranscriptFrame = serde_json::from_value(value).map_err(|e| {
                    RealtimeError::protocol(format!("invalid output.transcript.stop frame: {e}"))
                })?;
                Ok(Self::TranscriptStop { transcript_id: parsed.transcript_id })
            }

            "function_call" => {
                let parsed: WireFunctionCall = serde_json::from_value(value).map_err(|e| {
                    RealtimeError::protocol(format!("invalid function_call frame: {e}"))
                })?;
                let call_id = parsed.call_id.filter(|s| !s.trim().is_empty()).ok_or_else(|| {
                    RealtimeError::protocol("function_call frame missing non-empty call_id")
                })?;
                let name = parsed.name.filter(|s| !s.trim().is_empty()).ok_or_else(|| {
                    RealtimeError::protocol("function_call frame missing non-empty name")
                })?;
                let arguments = parsed.arguments.unwrap_or_else(|| json!({}));
                Ok(Self::FunctionCall { call_id, name, arguments })
            }

            "interaction.status_update" => {
                let parsed: WireStatusUpdate = serde_json::from_value(value).map_err(|e| {
                    RealtimeError::protocol(format!("invalid interaction.status_update frame: {e}"))
                })?;
                let usage = parsed.usage.as_ref().and_then(|u| parse_interactions_usage(u, true));
                Ok(Self::StatusUpdate { status: parsed.status, usage })
            }

            "usage_update" => {
                let usage_src = value.get("usage").unwrap_or(&value);
                let usage = parse_interactions_usage(usage_src, false);
                Ok(Self::UsageUpdate { usage })
            }

            "interaction.requires_reconnection" => {
                let parsed: WireReconnect = serde_json::from_value(value).map_err(|e| {
                    RealtimeError::protocol(format!(
                        "invalid interaction.requires_reconnection frame: {e}"
                    ))
                })?;
                let time_left = parsed.time_left.or(parsed.time_left_camel);
                let rotation_window = time_left.as_deref().and_then(parse_duration_string);
                Ok(Self::RequiresReconnection { time_left, rotation_window })
            }

            "interaction.completed" => {
                let parsed: WireTerminal = serde_json::from_value(value).map_err(|e| {
                    RealtimeError::protocol(format!("invalid interaction.completed frame: {e}"))
                })?;
                let usage = parsed.usage.as_ref().and_then(|u| parse_interactions_usage(u, true));
                Ok(Self::Terminal { kind: ServerTerminalKind::Completed, usage })
            }

            "interaction.cancelled" | "interaction.canceled" => {
                let parsed: WireTerminal = serde_json::from_value(value).map_err(|e| {
                    RealtimeError::protocol(format!("invalid interaction.cancelled frame: {e}"))
                })?;
                let usage = parsed.usage.as_ref().and_then(|u| parse_interactions_usage(u, true));
                Ok(Self::Terminal { kind: ServerTerminalKind::Cancelled, usage })
            }

            "error" => Ok(Self::Error(WireError::from_frame_value(&value))),

            // Forward-compatibility rule: silently ignore `step.*` and unknown future events.
            _ => Ok(Self::Ignored),
        }
    }
}

pub(super) fn decode_audio_base64(data_b64: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(data_b64)
        .map_err(|e| RealtimeError::protocol(format!("invalid audio base64: {e}")))
}

pub(super) fn compile_interactions_tools(
    tools: Option<&[ToolDefinition]>,
) -> Result<Vec<InteractionTool>> {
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
        let parameters = match &def.parameters {
            Some(raw_schema) => cache.get_or_compile(raw_schema, &adapter).map_err(|e| {
                RealtimeError::config(format!(
                    "failed to compile Draft 2020-12 schema for tool '{}': {e}",
                    def.name
                ))
            })?,
            None => adapter.empty_schema(),
        };
        compiled.push(InteractionTool {
            kind: "function",
            name: def.name.clone(),
            description: def.description.clone(),
            parameters,
        });
    }
    Ok(compiled)
}

/// Construct the typed request DTO for `POST /v1beta/interactions`.
pub(super) fn build_create_request_dto(
    model: &str,
    config: &RealtimeConfig,
) -> Result<CreateInteractionRequest> {
    let profile = InteractionsModelProfile::from_model_id(model);
    let ParsedProfileConfig { store, thinking_level, audio_config, .. } =
        profile.parse_config(config)?;
    let seeded_input = SeededInput::parse(config.extra.as_ref());
    let tools = compile_interactions_tools(config.tools.as_deref())?;

    let language = config.language.as_ref().map(|l| l.as_str().to_string()).or_else(|| {
        config
            .extra
            .as_ref()
            .and_then(|e| e.get("language_code"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    let speech_config = if config.voice.is_some() || language.is_some() {
        Some([SpeechConfigEntry { voice: config.voice.clone(), language }])
    } else {
        None
    };

    let transcription_config =
        config.input_audio_transcription.as_ref().map(|tc| WireTranscriptionConfig {
            language_codes: tc
                .language_codes
                .iter()
                .map(|code| code.as_str().to_string())
                .collect(),
            custom_vocabulary: tc.custom_vocabulary.clone().unwrap_or_default(),
        });

    Ok(CreateInteractionRequest {
        model: normalize_model_id(model),
        store,
        system_instruction: config.instruction.clone(),
        seeded_input,
        tools,
        generation_config: GenerationConfig {
            temperature: config.temperature,
            max_output_tokens: config.max_response_output_tokens,
            thinking_level,
            speech_config,
            audio_config,
            transcription_config,
        },
    })
}

/// Construct the JSON request body for `POST /v1beta/interactions`.
#[cfg(test)]
pub(crate) fn build_create_request(model: &str, config: &RealtimeConfig) -> Result<Value> {
    let dto = build_create_request_dto(model, config)?;
    serde_json::to_value(dto).map_err(Into::into)
}

pub(super) fn translate_user_parts<'a>(
    parts: &'a [adk_core::types::Part],
) -> Result<Vec<InputPart<'a>>> {
    let mut items = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            adk_core::types::Part::Text { text } => {
                items.push(InputPart::Text { text: text.as_str() });
            }
            adk_core::types::Part::InlineData { mime_type, data, .. } => {
                let b64 = base64::engine::general_purpose::STANDARD.encode(data);
                items.push(InputPart::Image {
                    mime_type: mime_type.as_str(),
                    data: Cow::Owned(b64),
                });
            }
            _ => {
                return Err(RealtimeError::config(
                    "Live Interactions inline input supports only text and inline media parts",
                ));
            }
        }
    }
    Ok(items)
}

pub(super) fn classify_wire_error(value: &Value) -> RealtimeError {
    WireError::from_frame_value(value).into_realtime_error()
}

fn is_expired_wire_error(code: &str, status: Option<&str>, message: &str) -> bool {
    let is_expired_token = |token: &str| {
        let trimmed = token.trim();
        trimmed.eq_ignore_ascii_case("interaction_expired")
            || trimmed.eq_ignore_ascii_case("not_found")
    };
    if is_expired_token(code) || status.is_some_and(is_expired_token) {
        return true;
    }
    is_expired_message(message)
}

pub(super) fn is_expired_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("invalid interaction_id")
        || lower.contains("already ended")
        || lower.contains("cannot be reconnected")
        || lower.contains("interaction_expired")
        || (lower.contains("interaction") && lower.contains("expired"))
        || lower.contains("interaction not found")
}

/// Parse Live Interactions `usage` / `usage_update` JSON into provider-neutral [`Usage`].
fn parse_interactions_usage(val: &Value, cumulative: bool) -> Option<Usage> {
    if !val.is_object() {
        return None;
    }
    serde_json::from_value::<WireUsage>(val.clone())
        .ok()
        .and_then(|wire| wire.into_usage(cumulative))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LanguageCode, ToolBehavior, VadConfig};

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
        let parts = [adk_core::types::Part::Text { text: "hi".into() }];
        let single = translate_user_parts(&parts).unwrap();
        let serialized = serde_json::to_value(ClientFrame::Input { content: single }).unwrap();
        assert_eq!(
            serialized,
            json!({
                "event_type": "input",
                "content": [{ "type": "text", "text": "hi" }]
            })
        );
    }

    #[test]
    fn build_create_request_emits_empty_transcription_config_when_unpinned() {
        let cfg = RealtimeConfig::default().with_transcription();
        let body = build_create_request("gemini-live-1", &cfg).expect("create request builds");
        assert_eq!(body["generation_config"]["transcription_config"], json!({}));
    }

    #[test]
    fn client_and_server_frames_preserve_wire_invariants() {
        let result_val = json!({"status": "accepted"});
        let fn_res = serde_json::to_value(ClientFrame::FunctionResult {
            call_id: "call-1",
            name: "submit",
            is_error: false,
            result: &result_val,
        })
        .unwrap();
        assert_eq!(fn_res["event_type"], json!("function_result"));
        assert!(fn_res.get("scheduling").is_none());

        assert!(matches!(
            ServerFrame::parse(r#"{"event_type":"step.started","step_id":"s1"}"#).unwrap(),
            ServerFrame::Ignored
        ));
        assert!(matches!(
            ServerFrame::parse(r#"{"event_type":"interaction.canceled"}"#).unwrap(),
            ServerFrame::Terminal { kind: ServerTerminalKind::Cancelled, .. }
        ));
    }

    #[test]
    fn model_profile_encloses_duplex_and_live_1_rules() {
        assert_eq!(
            InteractionsModelProfile::from_model_id("gemini-live-1"),
            InteractionsModelProfile::Live1
        );
        assert_eq!(
            InteractionsModelProfile::from_model_id("models/gemini-live-1"),
            InteractionsModelProfile::Live1
        );
        assert_eq!(
            InteractionsModelProfile::from_model_id("gemini-live-duplex-1"),
            InteractionsModelProfile::LiveDuplex1
        );
        assert_eq!(
            InteractionsModelProfile::from_model_id("models/gemini-live-duplex-1"),
            InteractionsModelProfile::LiveDuplex1
        );
        assert_eq!(
            InteractionsModelProfile::from_model_id("models/gemini-future-live"),
            InteractionsModelProfile::Other
        );

        let default_cfg = RealtimeConfig::default();
        assert_eq!(
            InteractionsModelProfile::Live1.resolve_thinking(&default_cfg).unwrap(),
            (None, false)
        );
        assert_eq!(
            InteractionsModelProfile::LiveDuplex1.resolve_thinking(&default_cfg).unwrap(),
            (None, true)
        );
        assert_eq!(
            InteractionsModelProfile::LiveDuplex1.default_silence_keepalive(),
            Some(Duration::from_millis(200))
        );
        assert_eq!(InteractionsModelProfile::Live1.default_silence_keepalive(), None);
        assert!(InteractionsModelProfile::Live1.supports_mid_session_input());
        assert!(!InteractionsModelProfile::LiveDuplex1.supports_mid_session_input());

        // Duplex 1 rejects minimal thinking, manual VAD, and store: true.
        let minimal_cfg = RealtimeConfig {
            extra: Some(json!({ "thinking_level": "minimal" })),
            ..Default::default()
        };
        assert!(matches!(
            build_create_request("gemini-live-duplex-1", &minimal_cfg),
            Err(RealtimeError::ConfigError(_))
        ));

        let manual_vad_cfg = RealtimeConfig::default()
            .with_vad(VadConfig { mode: VadMode::None, ..Default::default() });
        assert!(matches!(
            build_create_request("gemini-live-duplex-1", &manual_vad_cfg),
            Err(RealtimeError::ConfigError(_))
        ));
        assert!(build_create_request("gemini-live-1", &manual_vad_cfg).is_ok());

        let store_true_cfg =
            RealtimeConfig { extra: Some(json!({ "store": true })), ..Default::default() };
        assert!(matches!(
            build_create_request("gemini-live-1", &store_true_cfg),
            Err(RealtimeError::ConfigError(_))
        ));
        assert!(matches!(
            build_create_request("gemini-live-duplex-1", &store_true_cfg),
            Err(RealtimeError::ConfigError(_))
        ));

        // Create-time seeded extra.input + silent input_mode remains valid on Duplex 1.
        let seeded_cfg = RealtimeConfig {
            extra: Some(json!({
                "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "seeded" }] }]
            })),
            ..Default::default()
        };
        let duplex_body = build_create_request("gemini-live-duplex-1", &seeded_cfg).unwrap();
        assert_eq!(duplex_body["model"], json!("models/gemini-live-duplex-1"));
        assert_eq!(duplex_body["input_mode"], json!("silent"));
        assert!(duplex_body["input"].is_array());
    }

    #[test]
    fn parse_interactions_usage_preserves_duration_only_zero_token_reports() {
        let raw = json!({
            "total_audio_seconds": 15,
            "total_audio_video_seconds": 5
        });
        let parsed = parse_interactions_usage(&raw, true).expect("duration-only usage must parse");
        assert!(parsed.cumulative);
        assert_eq!(parsed.prompt_token_count, None);
        assert_eq!(parsed.total_token_count, None);
        assert_eq!(parsed.audio_seconds, Some(15));
        assert_eq!(parsed.audio_video_seconds, Some(5));

        let metered = crate::metering::RealtimeUsage::from_event_usage(&parsed).unwrap();
        assert_eq!(metered.audio_seconds, Some(15));
        assert_eq!(metered.audio_video_seconds, Some(5));
        assert_eq!(metered.total_tokens, 0);
    }

    #[test]
    fn store_disabled_witness_and_seeded_input_make_illegal_wire_states_unrepresentable() {
        assert_eq!(StoreDisabled::parse(None).unwrap(), StoreDisabled);
        assert_eq!(StoreDisabled::parse(Some(&json!({ "store": false }))).unwrap(), StoreDisabled);
        assert_eq!(serde_json::to_value(StoreDisabled).unwrap(), json!(false));
        assert!(matches!(
            StoreDisabled::parse(Some(&json!({ "store": true }))),
            Err(RealtimeError::ConfigError(_))
        ));
        assert!(matches!(
            StoreDisabled::parse(Some(&json!({ "store": "false" }))),
            Err(RealtimeError::ConfigError(_))
        ));

        // Setting `input_mode` without `input` emits neither field on the wire.
        let orphan_mode =
            RealtimeConfig { extra: Some(json!({ "input_mode": "silent" })), ..Default::default() };
        let body = build_create_request("gemini-live-1", &orphan_mode).unwrap();
        assert_eq!(body["store"], json!(false));
        assert!(body.get("input").is_none());
        assert!(body.get("input_mode").is_none());
    }

    #[test]
    fn wire_error_classifies_spend_cap_and_redacts_auth_messages() {
        let cap = WireError::from_code_and_message(
            "PERMISSION_DENIED",
            "Spend cap breached for project: projects/360365119564",
        )
        .into_realtime_error();
        assert!(matches!(
            cap,
            RealtimeError::ProviderRefused {
                code: crate::error::ProviderRefusalCode::SpendCapBreached,
                ..
            }
        ));
        assert!(!cap.to_string().contains("360365119564"), "{cap}");

        let billing = WireError::from_code_and_message(
            "PERMISSION_DENIED",
            "Billing disabled for project 999",
        )
        .into_realtime_error();
        assert!(matches!(
            billing,
            RealtimeError::ProviderRefused {
                code: crate::error::ProviderRefusalCode::BillingDisabled,
                ..
            }
        ));
        assert!(!billing.to_string().contains("999"), "{billing}");

        let auth = WireError::from_code_and_message(
            "unauthenticated",
            "invalid key AIzaSyLeakSecret987654321",
        )
        .into_realtime_error();
        assert!(matches!(auth, RealtimeError::AuthError(_)), "{auth:?}");
        assert!(auth.to_string().contains("UNAUTHENTICATED"), "{auth}");
        assert!(!auth.to_string().contains("AIzaSyLeakSecret"), "{auth}");

        let invalid = WireError::from_code_and_message(
            "INVALID_ARGUMENT",
            "Spend cap parameter not supported",
        )
        .into_realtime_error();
        assert!(matches!(invalid, RealtimeError::ServerError { .. }), "{invalid:?}");

        let unrecognized = WireError::from_code_and_message(
            "invalid_request",
            "Spend cap parameter not supported",
        )
        .into_realtime_error();
        assert!(matches!(unrecognized, RealtimeError::ServerError { .. }), "{unrecognized:?}");
    }

    #[test]
    fn wire_error_envelope_preserves_status_details_and_integer_code() {
        let cap_details = json!({
            "event_type": "error",
            "error": {
                "code": 403,
                "status": "PERMISSION_DENIED",
                "details": [
                    { "reason": "QUOTA_EXCEEDED" },
                    { "reason": "SPEND_CAP_BREACHED" }
                ],
                "message": "Spend cap breached for project: projects/360365119564"
            }
        });
        let err = classify_wire_error(&cap_details);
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
        assert!(!err.to_string().contains("360365119564"), "{err}");
        assert!(err.to_string().contains("PERMISSION_DENIED"), "{err}");
        assert!(err.to_string().contains("SPEND_CAP_BREACHED"), "{err}");

        let int_403_only = json!({
            "event_type": "error",
            "error": {
                "code": 403,
                "message": "Spend cap breached for project: projects/123456"
            }
        });
        let err_403 = classify_wire_error(&int_403_only);
        assert!(
            matches!(
                err_403,
                RealtimeError::ProviderRefused {
                    code: crate::error::ProviderRefusalCode::SpendCapBreached,
                    ..
                }
            ),
            "{err_403:?}"
        );
        assert!(!err_403.to_string().contains("123456"), "{err_403}");

        let int_403_auth = json!({
            "event_type": "error",
            "error": {
                "code": 403,
                "message": "Forbidden key AIzaSyLeakSecret987654321"
            }
        });
        let err_403_auth = classify_wire_error(&int_403_auth);
        assert!(matches!(err_403_auth, RealtimeError::AuthError(_)), "{err_403_auth:?}");
        assert!(err_403_auth.to_string().contains("http_status=403"), "{err_403_auth}");
        assert!(!err_403_auth.to_string().contains("AIzaSyLeakSecret"), "{err_403_auth}");

        let expired_takes_precedence = json!({
            "event_type": "error",
            "error": {
                "code": 404,
                "status": "NOT_FOUND",
                "details": [{ "reason": "SPEND_CAP_BREACHED" }],
                "message": "Interaction not found"
            }
        });
        assert!(matches!(
            classify_wire_error(&expired_takes_precedence),
            RealtimeError::InteractionExpired
        ));

        let frame = ServerFrame::parse(&cap_details.to_string()).expect("parse error frame");
        let ServerFrame::Error(wire_err) = frame else {
            panic!("expected ServerFrame::Error");
        };
        let info = wire_err.into_error_info();
        assert_eq!(info.error_type, "provider_refused");
        assert_eq!(info.code.as_deref(), Some("spend_cap_breached"));
        assert!(!info.message.contains("360365119564"), "{info:?}");

        // Malformed sibling fields must not drop classification or expiration metadata.
        let malformed_details = json!({
            "event_type": "error",
            "error": {
                "code": 403,
                "status": "PERMISSION_DENIED",
                "details": "unexpected-string",
                "message": "Spend cap breached for project: projects/555"
            }
        });
        let malformed_err = classify_wire_error(&malformed_details);
        assert!(
            matches!(
                malformed_err,
                RealtimeError::ProviderRefused {
                    code: crate::error::ProviderRefusalCode::SpendCapBreached,
                    ..
                }
            ),
            "{malformed_err:?}"
        );
        assert!(!malformed_err.to_string().contains("555"), "{malformed_err}");

        let malformed_status_type = json!({
            "event_type": "error",
            "error": {
                "code": 403,
                "status": 403,
                "message": "Spend cap breached for project: projects/777"
            }
        });
        assert!(matches!(
            classify_wire_error(&malformed_status_type),
            RealtimeError::ProviderRefused {
                code: crate::error::ProviderRefusalCode::SpendCapBreached,
                ..
            }
        ));

        let non_object_error = json!({
            "event_type": "error",
            "error": "oops",
            "code": 403,
            "status": "PERMISSION_DENIED",
            "message": "Spend cap breached for project: projects/888"
        });
        assert!(matches!(
            classify_wire_error(&non_object_error),
            RealtimeError::ProviderRefused {
                code: crate::error::ProviderRefusalCode::SpendCapBreached,
                ..
            }
        ));

        let expired_with_bad_details = json!({
            "event_type": "error",
            "error": { "code": "interaction_expired", "details": {}, "message": "gone" }
        });
        assert!(matches!(
            classify_wire_error(&expired_with_bad_details),
            RealtimeError::InteractionExpired
        ));

        let invalid_code_not_found_status = json!({
            "event_type": "error",
            "error": { "code": "invalid_request", "status": " NOT_FOUND ", "message": "gone" }
        });
        assert!(matches!(
            classify_wire_error(&invalid_code_not_found_status),
            RealtimeError::InteractionExpired
        ));

        let bool_code_permission_denied = json!({
            "event_type": "error",
            "error": { "code": true, "status": "PERMISSION_DENIED", "message": "denied secret123" }
        });
        let bool_err = classify_wire_error(&bool_code_permission_denied);
        assert!(matches!(bool_err, RealtimeError::AuthError(_)), "{bool_err:?}");
        assert!(!bool_err.to_string().contains("secret123"), "{bool_err}");

        // Higher-precedence allowlisted code reason must not be shadowed by lower-precedence detail.
        let code_beats_detail = json!({
            "event_type": "error",
            "error": {
                "code": "SPEND_CAP_BREACHED",
                "details": [{ "reason": "QUOTA_EXCEEDED" }],
                "message": "cap hit"
            }
        });
        assert!(matches!(
            classify_wire_error(&code_beats_detail),
            RealtimeError::ProviderRefused {
                code: crate::error::ProviderRefusalCode::SpendCapBreached,
                ..
            }
        ));

        // Non-canonical numeric strings must not be treated as HTTP status codes.
        for raw_code in ["+403", "0403"] {
            let weird_code = json!({
                "event_type": "error",
                "error": { "code": raw_code, "message": "custom error" }
            });
            assert!(
                matches!(classify_wire_error(&weird_code), RealtimeError::ServerError { .. }),
                "expected ServerError for code={raw_code}"
            );
        }

        // Canonical stringified HTTP 403 behaves like integer 403.
        let str_403 = json!({
            "event_type": "error",
            "error": { "code": "403", "status": "PERMISSION_DENIED", "message": "denied" }
        });
        let str_403_wire = WireError::from_frame_value(&str_403);
        assert_eq!(str_403_wire.code, "PERMISSION_DENIED");
        assert!(matches!(str_403_wire.into_realtime_error(), RealtimeError::AuthError(_)));
    }

    #[test]
    fn wire_error_rejects_unallowlisted_status_and_invalid_inner_shadows() {
        // Unallowlisted status-only frame must not promote status into WireError.code.
        let unallowlisted_status = json!({
            "event_type": "error",
            "error": { "status": "CUSTOM_SECRET_LEAK", "message": "oops" }
        });
        let wire = WireError::from_frame_value(&unallowlisted_status);
        assert_eq!(wire.code, "unknown");
        let err = wire.into_realtime_error();
        assert!(matches!(err, RealtimeError::ServerError { ref code, .. } if code == "unknown"));

        // Invalid code paired with unallowlisted status also falls back to "unknown".
        let bool_unallowlisted = json!({
            "event_type": "error",
            "error": { "code": true, "status": "CUSTOM_SECRET_LEAK", "message": "oops" }
        });
        assert_eq!(WireError::from_frame_value(&bool_unallowlisted).code, "unknown");

        // Unrecognized status must not mask an allowlisted code.
        let masked_code = json!({
            "event_type": "error",
            "error": {
                "status": "CUSTOM",
                "code": "PERMISSION_DENIED",
                "message": "denied secret123"
            }
        });
        let masked_wire = WireError::from_frame_value(&masked_code);
        assert_eq!(masked_wire.code, "PERMISSION_DENIED");
        let masked_err = masked_wire.into_realtime_error();
        assert!(matches!(masked_err, RealtimeError::AuthError(_)), "{masked_err:?}");
        assert!(masked_err.to_string().contains("status=PERMISSION_DENIED"), "{masked_err}");
        assert!(!masked_err.to_string().contains("CUSTOM"), "{masked_err}");
        assert!(!masked_err.to_string().contains("secret123"), "{masked_err}");

        // Malformed, non-integer, or blank inner codes must fall back to outer code: 403.
        for bad_code in [json!(true), json!(403.0), json!({}), json!([]), json!(""), json!("   ")] {
            let frame = json!({
                "event_type": "error",
                "error": { "code": bad_code, "message": "denied secret999" },
                "code": 403
            });
            let wire = WireError::from_frame_value(&frame);
            assert_eq!(wire.code, "403", "inner code={bad_code:?} shadowed outer 403");
            let err = wire.into_realtime_error();
            assert!(
                matches!(err, RealtimeError::AuthError(_)),
                "expected AuthError for inner code={bad_code:?}, got {err:?}"
            );
            assert!(err.to_string().contains("http_status=403"), "{err}");
            assert!(!err.to_string().contains("secret999"), "{err}");
        }

        // Blank inner status/message and empty inner details fall back to valid outer fields.
        let blank_status = json!({
            "event_type": "error",
            "error": { "code": 403, "status": "   ", "message": "denied secret" },
            "status": "PERMISSION_DENIED"
        });
        let blank_status_wire = WireError::from_frame_value(&blank_status);
        assert_eq!(blank_status_wire.code, "PERMISSION_DENIED");
        let blank_status_err = blank_status_wire.into_realtime_error();
        assert!(matches!(blank_status_err, RealtimeError::AuthError(_)));
        assert!(blank_status_err.to_string().contains("status=PERMISSION_DENIED"));
        assert!(!blank_status_err.to_string().contains("secret"));

        let blank_message = json!({
            "event_type": "error",
            "error": { "code": 403, "message": "   " },
            "message": "Spend cap breached for project: projects/12345"
        });
        let blank_msg_err = classify_wire_error(&blank_message);
        assert!(matches!(
            blank_msg_err,
            RealtimeError::ProviderRefused {
                code: crate::error::ProviderRefusalCode::SpendCapBreached,
                ..
            }
        ));
        assert!(!blank_msg_err.to_string().contains("12345"));

        let empty_details = json!({
            "event_type": "error",
            "error": { "code": 403, "details": [], "message": "denied" },
            "details": [{ "reason": "SPEND_CAP_BREACHED" }]
        });
        let empty_details_err = classify_wire_error(&empty_details);
        assert!(matches!(
            empty_details_err,
            RealtimeError::ProviderRefused {
                code: crate::error::ProviderRefusalCode::SpendCapBreached,
                ..
            }
        ));

        // Unrecognized non-empty inner details must not shadow valid outer details.
        let unrecognized_details = json!({
            "event_type": "error",
            "error": {
                "code": 403,
                "details": [{ "@type": "type.googleapis.com/google.rpc.DebugInfo" }],
                "message": "denied secret"
            },
            "details": [{ "reason": "SPEND_CAP_BREACHED" }]
        });
        let unrecognized_details_err = classify_wire_error(&unrecognized_details);
        assert!(matches!(
            unrecognized_details_err,
            RealtimeError::ProviderRefused {
                code: crate::error::ProviderRefusalCode::SpendCapBreached,
                ..
            }
        ));
        assert!(!unrecognized_details_err.to_string().contains("secret"));

        // Unrecognized non-blank inner status must not shadow valid outer RPC status.
        let custom_inner_status_no_code = json!({
            "event_type": "error",
            "error": {
                "status": "CUSTOM",
                "message": "Spend cap breached for project: projects/12345"
            },
            "status": "PERMISSION_DENIED"
        });
        let custom_no_code_wire = WireError::from_frame_value(&custom_inner_status_no_code);
        assert_eq!(custom_no_code_wire.code, "PERMISSION_DENIED");
        let custom_no_code_err = custom_no_code_wire.into_realtime_error();
        assert!(matches!(
            custom_no_code_err,
            RealtimeError::ProviderRefused {
                code: crate::error::ProviderRefusalCode::SpendCapBreached,
                ..
            }
        ));
        assert!(!custom_no_code_err.to_string().contains("12345"));

        let custom_inner_status_403 = json!({
            "event_type": "error",
            "error": { "code": 403, "status": "CUSTOM", "message": "denied secret" },
            "status": "PERMISSION_DENIED"
        });
        let custom_403_wire = WireError::from_frame_value(&custom_inner_status_403);
        assert_eq!(custom_403_wire.code, "PERMISSION_DENIED");
        let custom_403_err = custom_403_wire.into_realtime_error();
        assert!(matches!(custom_403_err, RealtimeError::AuthError(_)));
        assert!(custom_403_err.to_string().contains("status=PERMISSION_DENIED"));
        assert!(!custom_403_err.to_string().contains("secret"));

        let custom_inner_status_not_found = json!({
            "event_type": "error",
            "error": { "code": "invalid_request", "status": "CUSTOM", "message": "gone" },
            "status": "NOT_FOUND"
        });
        assert!(matches!(
            classify_wire_error(&custom_inner_status_not_found),
            RealtimeError::InteractionExpired
        ));

        // Inner allowlisted code must outrank outer status when inner status is unrecognized.
        let inner_code_beats_outer_status = json!({
            "event_type": "error",
            "error": {
                "code": "PERMISSION_DENIED",
                "status": "CUSTOM",
                "message": "denied secret"
            },
            "status": "INVALID_ARGUMENT"
        });
        let inner_beats_wire = WireError::from_frame_value(&inner_code_beats_outer_status);
        assert_eq!(inner_beats_wire.code, "PERMISSION_DENIED");
        let inner_beats_err = inner_beats_wire.into_realtime_error();
        assert!(matches!(inner_beats_err, RealtimeError::AuthError(_)));
        assert!(inner_beats_err.to_string().contains("status=PERMISSION_DENIED"));
        assert!(!inner_beats_err.to_string().contains("INVALID_ARGUMENT"));
        assert!(!inner_beats_err.to_string().contains("secret"));

        // Untrimmed / lowercase canonical RPC status names are emitted canonically.
        for frame in [
            json!({
                "event_type": "error",
                "error": { "code": 403, "status": " PERMISSION_DENIED ", "message": "denied" }
            }),
            json!({
                "event_type": "error",
                "error": { "status": " PERMISSION_DENIED ", "message": "denied" }
            }),
            json!({
                "event_type": "error",
                "error": { "status": " permission_denied ", "message": "denied" }
            }),
            json!({
                "event_type": "error",
                "error": { "code": " PERMISSION_DENIED ", "message": "denied" }
            }),
            json!({
                "event_type": "error",
                "error": { "code": " 403 ", "status": " PERMISSION_DENIED ", "message": "denied" }
            }),
        ] {
            let wire = WireError::from_frame_value(&frame);
            assert_eq!(wire.code, "PERMISSION_DENIED", "frame={frame}");
            assert!(matches!(wire.into_realtime_error(), RealtimeError::AuthError(_)));
        }
    }
}
