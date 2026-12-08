//! Configuration types for realtime sessions.

use crate::audio::AudioEncoding;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::ops::{Deref, DerefMut};

/// Controls how the realtime session handles user interruptions during agent
/// audio output.
///
/// When set to [`Automatic`](InterruptionDetection::Automatic), the session
/// uses voice activity detection to detect user speech onset and immediately
/// cancels the current agent audio output, enabling natural conversational
/// turn-taking.
///
/// When set to [`Manual`](InterruptionDetection::Manual) (the default), the
/// session relies on explicit API calls (e.g. `response.cancel`) to signal
/// that the user is interrupting. This gives the application full control
/// over interruption behavior.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterruptionDetection {
    /// Rely on explicit API calls to signal interruptions.
    ///
    /// The application is responsible for detecting user speech and calling
    /// the appropriate cancellation method on the session. No automatic
    /// voice activity detection is performed for interruption purposes.
    #[default]
    Manual,
    /// Detect user speech onset and cancel the current agent audio output.
    ///
    /// The session monitors incoming audio for voice activity. When user
    /// speech is detected while the agent is producing audio, the agent's
    /// audio output is automatically cancelled, allowing the user to
    /// take the conversational turn.
    Automatic,
}

/// Voice Activity Detection mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VadMode {
    /// Server-side VAD (default for most providers).
    #[default]
    ServerVad,
    /// Semantic VAD (OpenAI-specific).
    SemanticVad,
    /// No automatic VAD - manual turn management.
    ///
    /// **The application becomes responsible for turn detection.** On Gemini
    /// Live this sends
    /// `setup.realtimeInputConfig.automaticActivityDetection.disabled = true`,
    /// after which the server performs no turn detection at all and the client
    /// must send `activityStart` / `activityEnd` itself, via the
    /// `ActivitySignaller` that a Gemini session offers only in this mode.
    /// Selecting this and never signalling leaves a session that never takes
    /// a turn.
    None,
}

/// How readily the provider decides that speech has **started**.
///
/// Coarse levels, because that is what Gemini Live exposes; `threshold` is a
/// raw probability and is not representable there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartOfSpeechSensitivity {
    /// Detect the start of speech more often.
    High,
    /// Detect it less often.
    Low,
}

/// How readily the provider decides that speech has **ended**.
///
/// This does not compete with [`VadConfig::silence_duration_ms`] — the two are
/// sequential stages of one decision. Sensitivity governs whether silence is
/// judged to be an ending at all; the duration governs how long that ending
/// must persist before the turn closes. Setting both conservatively
/// (`Low` with a long silence budget) is two conservative stages in series,
/// which is a choice worth making deliberately rather than by accident.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndOfSpeechSensitivity {
    /// End the turn more eagerly.
    High,
    /// End it less eagerly.
    Low,
}

/// VAD configuration options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VadConfig {
    /// VAD mode to use.
    #[serde(rename = "type")]
    pub mode: VadMode,
    /// Silence duration (ms) before considering speech ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub silence_duration_ms: Option<u32>,
    /// Detection threshold (0.0 - 1.0).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f32>,
    /// Prefix padding (ms) to include before detected speech.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefix_padding_ms: Option<u32>,
    /// How readily speech start is detected. `None` leaves it to the provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_of_speech_sensitivity: Option<StartOfSpeechSensitivity>,
    /// How readily speech end is detected. `None` leaves it to the provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_of_speech_sensitivity: Option<EndOfSpeechSensitivity>,
    /// Whether to interrupt the model when user starts speaking.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interrupt_response: Option<bool>,
    /// Eagerness of turn detection (OpenAI-specific).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eagerness: Option<String>,
}

impl Default for VadConfig {
    /// Server VAD with **no tuning overrides**.
    ///
    /// Every field beyond `mode` is `None` on purpose, so that `Some(_)` means
    /// "the caller chose this" and nothing else can. Previously this carried
    /// `silence_duration_ms: Some(500)` and `interrupt_response: Some(true)`,
    /// which made a default indistinguishable from a decision — and both
    /// provider projections dutifully forwarded them, installing an
    /// end-of-speech threshold nobody selected as live turn-taking policy.
    ///
    /// The number was not harmless. Gemini's server default is roughly 800 ms
    /// and Google recommends 500 ms only as a floor, warning that lower
    /// thresholds "often cause fragmented audio that degrades transcription
    /// and model response quality". Asking for server VAD now means asking
    /// for the provider's own tuning, which is what it reads like.
    ///
    /// This is why the projections need no rule about which values to trust:
    /// there is no default left to mistake for a choice.
    fn default() -> Self {
        Self {
            start_of_speech_sensitivity: None,
            end_of_speech_sensitivity: None,
            mode: VadMode::ServerVad,
            silence_duration_ms: None,
            threshold: None,
            prefix_padding_ms: None,
            interrupt_response: None,
            eagerness: None,
        }
    }
}

impl VadConfig {
    /// Create a server VAD config with default settings.
    pub fn server_vad() -> Self {
        Self::default()
    }

    /// Create a semantic VAD config (OpenAI).
    pub fn semantic_vad() -> Self {
        Self { mode: VadMode::SemanticVad, ..Default::default() }
    }

    /// Create a config with VAD disabled.
    pub fn disabled() -> Self {
        Self { mode: VadMode::None, ..Default::default() }
    }

    /// Set silence duration threshold.
    pub fn with_silence_duration(mut self, ms: u32) -> Self {
        self.silence_duration_ms = Some(ms);
        self
    }

    /// Set whether to interrupt on user speech.
    pub fn with_interrupt(mut self, interrupt: bool) -> Self {
        self.interrupt_response = Some(interrupt);
        self
    }
}

impl From<adk_core::ToolContract> for ToolDefinition {
    fn from(contract: adk_core::ToolContract) -> Self {
        Self {
            name: contract.name,
            description: Some(contract.description),
            parameters: contract.schema.parameters,
            behavior: None,
            // A contract declares no effect; repeating the call may repeat a
            // side effect, so it is treated as non-idempotent.
            effect: adk_core::ToolEffect::NonIdempotent,
        }
    }
}

/// The default effect of a declared tool: non-idempotent, because repeating
/// an undeclared call may repeat its side effect.
fn default_tool_effect() -> adk_core::ToolEffect {
    adk_core::ToolEffect::NonIdempotent
}

/// Execution behavior of a declared realtime tool.
///
/// This models the Gemini Live `behavior` field on a function declaration:
/// `BLOCKING` holds the turn until the client returns the function response,
/// while `NON_BLOCKING` lets the model continue generating while the tool
/// executes. `None` omits the field and keeps the provider default.
///
/// The OpenAI Realtime API defines no such field, so the OpenAI session setup
/// ignores this value. Callers who need a provider-agnostic async contract
/// should not infer one from this hint — it is a Gemini-scoped declaration.
///
/// # Example
///
/// ```rust
/// use adk_realtime::config::{ToolBehavior, ToolDefinition};
///
/// let def = ToolDefinition::new("request_payment")
///     .with_behavior(ToolBehavior::NonBlocking);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ToolBehavior {
    /// Hold the turn until the function response returns.
    Blocking,
    /// Let the model continue while the tool executes.
    NonBlocking,
}

/// Tool/function definition for realtime sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    /// Tool name.
    pub name: String,
    /// Tool description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// JSON Schema for parameters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Value>,
    /// Execution behavior hint (Gemini Live only; see [`ToolBehavior`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub behavior: Option<ToolBehavior>,
    /// The side-effect class of calls to this tool, threaded into the
    /// governed call the runner authorizes. Defaults to
    /// [`ToolEffect::NonIdempotent`](adk_core::ToolEffect::NonIdempotent):
    /// repeating an undeclared call may repeat its effect, so a call
    /// cancelled after it started cannot be reported as a success.
    #[serde(default = "default_tool_effect")]
    pub effect: adk_core::ToolEffect,
}

impl ToolDefinition {
    /// Create a new tool definition.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: None,
            parameters: None,
            behavior: None,
            effect: adk_core::ToolEffect::NonIdempotent,
        }
    }

    /// Set the side-effect class of calls to this tool.
    pub fn with_effect(mut self, effect: adk_core::ToolEffect) -> Self {
        self.effect = effect;
        self
    }

    /// Set the tool description.
    pub fn with_description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    /// Set the parameters schema.
    pub fn with_parameters(mut self, schema: Value) -> Self {
        self.parameters = Some(schema);
        self
    }

    /// The [`ToolOrigin`](adk_core::ToolOrigin) of governed calls to the native handler a
    /// [`RealtimeRunner`](crate::RealtimeRunner) registers under this definition:
    /// [`REALTIME_HANDLER_ORIGIN`](crate::runner::REALTIME_HANDLER_ORIGIN) and a digest of
    /// the name, description, and parameters.
    ///
    /// The origin is part of a held call's
    /// [fingerprint](adk_core::ToolConfirmationRequest::fingerprint), so build a pre-approval
    /// for a handler's call with it.
    ///
    /// # Example
    ///
    /// ```rust
    /// use adk_core::{RunConfig, ToolApproval, ToolConfirmationRequest};
    /// use adk_realtime::config::ToolDefinition;
    /// use adk_realtime::runner::REALTIME_HANDLER_ORIGIN;
    /// use serde_json::json;
    ///
    /// let refund = ToolDefinition::new("refund").with_description("Refunds an order");
    /// assert_eq!(refund.handler_origin().source, REALTIME_HANDLER_ORIGIN);
    /// let reworded = refund.clone().with_description("Refunds any order");
    /// assert_ne!(refund.handler_origin(), reworded.handler_origin());
    ///
    /// // A runner whose `agent_name` is "voice", in app "shop", acts as this agent.
    /// let acting = RunConfig::default().acting_context_for("shop", "voice", "alice");
    /// let key = ToolConfirmationRequest::new("refund", json!({ "order": "A-1" }))
    ///     .with_origin(refund.handler_origin())
    ///     .with_acting_context(acting)
    ///     .fingerprint();
    /// let config = RunConfig::builder().tool_approval(key, ToolApproval::approve()).build();
    /// assert_eq!(config.tool_approvals.len(), 1);
    /// ```
    pub fn handler_origin(&self) -> adk_core::ToolOrigin {
        let declaration = serde_json::json!({
            "name": self.name,
            "description": self.description,
            "parameters": self.parameters,
        });
        adk_core::ToolOrigin::new(crate::runner::REALTIME_HANDLER_ORIGIN, &declaration, None)
    }

    /// Set the execution behavior hint (Gemini Live only).
    pub fn with_behavior(mut self, behavior: ToolBehavior) -> Self {
        self.behavior = Some(behavior);
        self
    }
}

/// Delivery scheduling of a function response, sent back with the response
/// itself (Gemini Live `toolResponse.functionResponses[].scheduling`).
///
/// Wire spelling proven by live probe against `models/gemini-3.8-live`
/// (2026-09-17, `/tmp/live_probe.py`, log in session record): `SILENT` was
/// accepted and the model stayed quiet about the result (0 audio bytes in
/// 25 s); `INTERRUPT` was accepted and the model spoke the result (~172 kB
/// audio, turn completed); `INTERRUPTED` was rejected with WS 1007
/// `Invalid value at 'tool_response.function_responses[0].scheduling'` —
/// the model-page spelling is a documentation error. `WHEN_IDLE` is in the
/// same documented enum; its acceptance was confirmed by a follow-up probe
/// case (see scheduling enum history in this file's git log).
///
/// Like [`ToolBehavior`], this has no OpenAI Realtime counterpart: the
/// OpenAI session setup ignores it.
///
/// # Example
///
/// ```rust
/// use adk_realtime::config::FunctionResponseScheduling;
///
/// let scheduling = FunctionResponseScheduling::WhenIdle;
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FunctionResponseScheduling {
    /// Deliver silently; the model uses the knowledge later in the discussion.
    Silent,
    /// Wait until the model finishes what it is currently doing.
    WhenIdle,
    /// Interrupt what the model is doing and report the response right away.
    Interrupt,
}

/// A spoken-language tag, validated and stored in BCP 47 display casing.
///
/// The parse checks shape only. There is no allowlist of languages or
/// regions. A 2–3 letter language subtag may be followed by subtags of 2–8
/// ASCII letters or digits (`en`, `en-US`, `fr-CA`, `zh-Hant`). The stored
/// spelling is canonical: language lowercase, a 2-letter region uppercase,
/// a 4-letter script in title case, and every other subtag lowercase.
/// `en-us` and `en-US` are the same tag. An empty tag, a non-ASCII tag, an
/// underscore, an empty subtag, or a one-character subtag is rejected, so
/// private-use and extension tags never reach a provider.
///
/// Serializes transparently as its canonical string. Deserialization is
/// fail-closed: a malformed value in a stored config is an error, never a
/// pass-through.
///
/// # Example
///
/// ```
/// use adk_realtime::config::LanguageCode;
///
/// assert_eq!(LanguageCode::parse("en-us").unwrap().as_str(), "en-US");
/// assert_eq!(LanguageCode::parse("fr-CA").unwrap().as_str(), "fr-CA");
/// assert!(LanguageCode::parse("fr_CA").is_err());
/// assert!(LanguageCode::parse("").is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct LanguageCode(String);

/// A value was not a structurally valid RFC 5646 language tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageCodeError {
    value: String,
}

impl std::fmt::Display for LanguageCodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid RFC 5646 language tag: {:?}", self.value)
    }
}

impl std::error::Error for LanguageCodeError {}

impl LanguageCode {
    /// Parse a language tag and store its BCP 47 display spelling.
    ///
    /// # Errors
    ///
    /// Returns [`LanguageCodeError`] when the tag is empty or non-ASCII, has
    /// an empty subtag, does not start with a 2–3 letter language, or has a
    /// later subtag outside 2–8 ASCII letters or digits.
    pub fn parse(value: impl AsRef<str>) -> std::result::Result<Self, LanguageCodeError> {
        let value = value.as_ref();
        let invalid = || LanguageCodeError { value: value.to_string() };
        if value.is_empty() || !value.is_ascii() {
            return Err(invalid());
        }
        let subtags: Vec<&str> = value.split('-').collect();
        if subtags.iter().any(|subtag| subtag.is_empty()) {
            return Err(invalid());
        }
        let language = subtags[0];
        if !(2..=3).contains(&language.len())
            || !language.bytes().all(|byte| byte.is_ascii_alphabetic())
        {
            return Err(invalid());
        }
        for subtag in &subtags[1..] {
            if !(2..=8).contains(&subtag.len())
                || !subtag.bytes().all(|byte| byte.is_ascii_alphanumeric())
            {
                return Err(invalid());
            }
        }
        let mut canonical = String::with_capacity(value.len());
        canonical.push_str(&language.to_ascii_lowercase());
        for subtag in &subtags[1..] {
            canonical.push('-');
            if subtag.len() == 2 && subtag.bytes().all(|byte| byte.is_ascii_alphabetic()) {
                canonical.push_str(&subtag.to_ascii_uppercase());
            } else if subtag.len() == 4 && subtag.bytes().all(|byte| byte.is_ascii_alphabetic()) {
                let mut chars = subtag.chars();
                let Some(first) = chars.next() else {
                    return Err(invalid());
                };
                canonical.push(first.to_ascii_uppercase());
                for rest in chars {
                    canonical.push(rest.to_ascii_lowercase());
                }
            } else {
                canonical.push_str(&subtag.to_ascii_lowercase());
            }
        }
        Ok(Self(canonical))
    }

    /// The canonical tag (`en-US`, `zh-Hant`).
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for LanguageCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<&str> for LanguageCode {
    type Error = LanguageCodeError;

    fn try_from(value: &str) -> std::result::Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl TryFrom<String> for LanguageCode {
    type Error = LanguageCodeError;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl<'de> Deserialize<'de> for LanguageCode {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(value).map_err(serde::de::Error::custom)
    }
}

/// Configuration for a realtime session.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RealtimeConfig {
    /// Model to use (provider-specific).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,

    /// System instruction for the agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instruction: Option<String>,

    /// Voice to use for audio output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,

    /// Spoken language pinned for the session, validated as an RFC 5646
    /// tag. Gemini Live sends it as `speechConfig.languageCode`; providers
    /// without a language field never emit it. `None` leaves detection to
    /// the provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<LanguageCode>,

    /// Whether the provider may resume this session after a disconnect.
    /// `None` and `Some(true)` both enable it (the default); `Some(false)`
    /// keeps the provider from issuing a resumption handle in its setup.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_resumption: Option<bool>,

    /// Output modalities: ["text"], ["audio"], or ["text", "audio"].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modalities: Option<Vec<String>>,

    /// Input audio format.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_audio_format: Option<AudioEncoding>,

    /// Output audio format.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_audio_format: Option<AudioEncoding>,

    /// VAD configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_detection: Option<VadConfig>,

    /// Available tools/functions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolDefinition>>,

    /// Tool selection mode: "auto", "none", "required".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<String>,

    /// Whether to include input audio transcription.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_audio_transcription: Option<TranscriptionConfig>,

    /// Temperature for response generation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,

    /// Maximum output tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_response_output_tokens: Option<u32>,

    /// Cached content resource name (e.g. `cachedContents/1234`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_content: Option<String>,

    /// Interruption detection mode for voice sessions.
    ///
    /// Controls whether the session automatically detects user speech to
    /// cancel agent audio output, or relies on explicit API calls.
    /// Defaults to [`Manual`](InterruptionDetection::Manual) when `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interruption_detection: Option<InterruptionDetection>,

    /// Enable emotion-aware ("affective") dialog, where the model adapts its
    /// tone to the user's emotional state. Gemini Live only, honored per
    /// model on the v1beta endpoint (see `capabilities_for`); ignored by
    /// other providers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub affective_dialog: Option<bool>,

    /// Let the model proactively ignore irrelevant audio (background speech,
    /// noise) instead of responding to it. Gemini Live only, honored per
    /// model (see `capabilities_for`); ignored by other providers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proactive_audio: Option<bool>,

    /// Provider-specific options.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra: Option<Value>,
}

/// A delta payload for safely updating an active realtime session.
///
/// Wraps `RealtimeConfig` to prevent struct duplication. Since all fields are
/// `Option<T>` and skip serialization if `None`, omitting fields preserves
/// the server's active state.
///
/// **⚠️ WARNING:** You must construct a *fresh* configuration containing **only**
/// the fields to modify. Wrapping your original startup config will resend
/// immutable fields (like `model`), causing the provider to reject the update.
///
/// This is the idiomatic mechanism for dynamic Finite State Machine (FSM) state
/// transitions, allowing seamless "persona shifts" or tool swaps without
/// dropping the audio connection.
///
/// # Example
///
/// ```rust
/// use adk_realtime::config::{SessionUpdateConfig, RealtimeConfig};
///
/// // Update *only* the instruction mid-session.
/// let delta = SessionUpdateConfig(
///     RealtimeConfig::default().with_instruction("You are now a travel agent.")
/// );
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionUpdateConfig(pub RealtimeConfig);

impl Deref for SessionUpdateConfig {
    type Target = RealtimeConfig;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for SessionUpdateConfig {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl From<RealtimeConfig> for SessionUpdateConfig {
    fn from(config: RealtimeConfig) -> Self {
        Self(config)
    }
}

/// Transcription configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptionConfig {
    /// Transcription model to use.
    pub model: String,
    /// BCP-47 languages the input transcription may detect. Empty leaves
    /// automatic detection unconstrained; a non-empty list biases
    /// recognition toward exactly these languages. Gemini Live sends them
    /// as `inputAudioTranscription.languageCodes`; other providers ignore
    /// them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub language_codes: Vec<LanguageCode>,
    /// Optional domain vocabulary hints for speech recognition biasing.
    /// Gemini Live sends non-empty lists as `inputAudioTranscription.customVocabulary`;
    /// other providers ignore them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_vocabulary: Option<Vec<String>>,
}

impl TranscriptionConfig {
    /// Use whisper-1 for transcription.
    pub fn whisper() -> Self {
        Self { model: "whisper-1".to_string(), language_codes: Vec::new(), custom_vocabulary: None }
    }
}

impl RealtimeConfig {
    /// Create a new empty configuration.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a builder for RealtimeConfig.
    pub fn builder() -> RealtimeConfigBuilder {
        RealtimeConfigBuilder::new()
    }

    /// Set the model.
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Set the system instruction.
    pub fn with_instruction(mut self, instruction: impl Into<String>) -> Self {
        self.instruction = Some(instruction.into());
        self
    }

    /// Set the voice.
    pub fn with_voice(mut self, voice: impl Into<String>) -> Self {
        self.voice = Some(voice.into());
        self
    }

    /// Set output modalities.
    pub fn with_modalities(mut self, modalities: Vec<String>) -> Self {
        self.modalities = Some(modalities);
        self
    }

    /// Enable text and audio output.
    pub fn with_text_and_audio(mut self) -> Self {
        self.modalities = Some(vec!["text".to_string(), "audio".to_string()]);
        self
    }

    /// Enable audio-only output.
    pub fn with_audio_only(mut self) -> Self {
        self.modalities = Some(vec!["audio".to_string()]);
        self
    }

    /// Set VAD configuration.
    pub fn with_vad(mut self, vad: VadConfig) -> Self {
        self.turn_detection = Some(vad);
        self
    }

    /// Enable server-side VAD with default settings.
    pub fn with_server_vad(self) -> Self {
        self.with_vad(VadConfig::server_vad())
    }

    /// Disable automatic VAD, taking ownership of turn detection.
    ///
    /// See [`VadMode::None`] — on Gemini Live this is also what unlocks client
    /// `activityStart` / `activityEnd` signalling, which the protocol permits
    /// only while server-side detection is disabled.
    pub fn without_vad(mut self) -> Self {
        self.turn_detection = Some(VadConfig::disabled());
        self
    }

    /// Add a tool definition.
    pub fn with_tool(mut self, tool: ToolDefinition) -> Self {
        self.tools.get_or_insert_with(Vec::new).push(tool);
        self
    }

    /// Set multiple tools.
    pub fn with_tools(mut self, tools: Vec<ToolDefinition>) -> Self {
        self.tools = Some(tools);
        self
    }

    /// Enable input audio transcription.
    pub fn with_transcription(mut self) -> Self {
        self.input_audio_transcription = Some(TranscriptionConfig::whisper());
        self
    }

    /// Pin the languages input transcription may detect. Enables input
    /// transcription if it was not already enabled. An empty list leaves
    /// automatic detection unconstrained.
    pub fn with_transcription_language_codes(mut self, language_codes: Vec<LanguageCode>) -> Self {
        let mut transcription =
            self.input_audio_transcription.take().unwrap_or_else(TranscriptionConfig::whisper);
        transcription.language_codes = language_codes;
        self.input_audio_transcription = Some(transcription);
        self
    }

    /// Supply domain vocabulary hints for input audio transcription.
    ///
    /// Automatically enables `input_audio_transcription` (defaulting to
    /// [`TranscriptionConfig::whisper`]) if it was unset, and clears `custom_vocabulary` to `None`
    /// (omitted on the wire) when `vocabulary` is empty. On Gemini Live this field is
    /// setup-only: changing it on an active session causes `mutate_context` to return
    /// `ContextMutationOutcome::RequiresResumption` so the session reconnects cleanly.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use adk_realtime::config::RealtimeConfig;
    /// let config = RealtimeConfig::default()
    ///     .with_transcription_custom_vocabulary(["Kubernetes", "BigQuery"]);
    /// assert_eq!(
    ///     config.input_audio_transcription.as_ref().and_then(|t| t.custom_vocabulary.as_deref()),
    ///     Some(&["Kubernetes".to_string(), "BigQuery".to_string()][..]),
    /// );
    ///
    /// let cleared = config.with_transcription_custom_vocabulary(Vec::<String>::new());
    /// assert!(
    ///     cleared.input_audio_transcription.as_ref().and_then(|t| t.custom_vocabulary.as_ref()).is_none()
    /// );
    /// ```
    pub fn with_transcription_custom_vocabulary(
        mut self,
        vocabulary: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        let mut transcription =
            self.input_audio_transcription.take().unwrap_or_else(TranscriptionConfig::whisper);
        let words: Vec<String> = vocabulary.into_iter().map(Into::into).collect();
        transcription.custom_vocabulary = (!words.is_empty()).then_some(words);
        self.input_audio_transcription = Some(transcription);
        self
    }

    /// Set temperature.
    pub fn with_temperature(mut self, temp: f32) -> Self {
        self.temperature = Some(temp);
        self
    }

    /// Enable emotion-aware ("affective") dialog. Only honored by
    /// Gemini Live models whose capabilities include it; a no-op for other
    /// providers/models.
    pub fn with_affective_dialog(mut self, enabled: bool) -> Self {
        self.affective_dialog = Some(enabled);
        self
    }

    /// Pins the spoken language (RFC 5646, e.g. `"en-US"`).
    ///
    /// Gemini Live sends it as `speechConfig.languageCode`, which steers both the voice and
    /// the input/output transcription; without it the model detects the language per turn
    /// and short or accented utterances can be transcribed in the wrong one. Gemini
    /// native-audio output models choose the language automatically and do not honor it.
    ///
    /// Stored in the typed [`language`](Self::language) field, never in
    /// `extra`, so providers without a language field cannot leak it into
    /// their session setup.
    ///
    /// # Example
    ///
    /// ```
    /// use adk_realtime::config::LanguageCode;
    /// use adk_realtime::RealtimeConfig;
    ///
    /// let config = RealtimeConfig::default()
    ///     .with_voice("Kore")
    ///     .with_language(LanguageCode::parse("en-US").unwrap());
    /// assert_eq!(config.language.unwrap().as_str(), "en-US");
    /// assert!(config.extra.is_none());
    /// ```
    pub fn with_language(mut self, code: LanguageCode) -> Self {
        self.language = Some(code);
        self
    }

    /// Pins the spoken language from a string, validating it as RFC 5646.
    ///
    /// # Errors
    ///
    /// Returns [`LanguageCodeError`] when `code` is not a structurally
    /// valid tag; the config is not returned in that case.
    ///
    /// # Example
    ///
    /// ```
    /// use adk_realtime::RealtimeConfig;
    ///
    /// let config = RealtimeConfig::default().try_with_language("fr-CA").unwrap();
    /// assert_eq!(config.language.unwrap().as_str(), "fr-CA");
    /// assert!(RealtimeConfig::default().try_with_language("fr_CA").is_err());
    /// ```
    pub fn try_with_language(self, code: &str) -> std::result::Result<Self, LanguageCodeError> {
        Ok(self.with_language(LanguageCode::parse(code)?))
    }

    /// Sets whether the provider may resume this session after a
    /// disconnect. Resumption is on unless this is called with `false`;
    /// with `false` the Gemini Live setup carries no `sessionResumption`.
    pub fn with_session_resumption(mut self, enabled: bool) -> Self {
        self.session_resumption = Some(enabled);
        self
    }

    /// Turns on Gemini Live context window compression (a sliding window).
    ///
    /// The server drops the oldest turns once the context reaches `trigger_tokens` (default:
    /// 80% of the model's context window). Google documents that without it a session ends
    /// after about 15 minutes of audio, or about 2 once video frames are sent, and that with
    /// it the session has no length limit (each connection still lasts about 10 minutes).
    ///
    /// Stored under `extra.context_window_compression`: `true`, or
    /// `{"trigger_tokens": n}` when a threshold is given. The object form also accepts
    /// `target_tokens`, the size to cut back to (default: half of `trigger_tokens`). An
    /// `extra` value that is not a JSON object is replaced. The OpenAI Realtime session
    /// copies every `extra` key into its `session.update`, so set it only for a Gemini Live
    /// model.
    ///
    /// # Example
    ///
    /// ```
    /// use adk_realtime::RealtimeConfig;
    ///
    /// let config = RealtimeConfig::default().with_context_window_compression(None);
    /// assert_eq!(config.extra.unwrap()["context_window_compression"], true);
    /// ```
    pub fn with_context_window_compression(self, trigger_tokens: Option<u64>) -> Self {
        let value = match trigger_tokens {
            Some(tokens) => serde_json::json!({ "trigger_tokens": tokens }),
            None => Value::Bool(true),
        };
        self.with_extra("context_window_compression", value)
    }

    /// Like [`Self::with_context_window_compression`], but pins both the
    /// compression threshold (`triggerTokens`) and the size the window is cut
    /// back to (`slidingWindow.targetTokens`) — the endpoint accepts both
    /// on gemini-4-live (verified at 16000/8000). Either may be `None` to
    /// keep the server default for that side.
    pub fn with_sliding_window(
        self,
        trigger_tokens: Option<u64>,
        target_tokens: Option<u64>,
    ) -> Self {
        let mut opts = serde_json::Map::new();
        if let Some(tokens) = trigger_tokens {
            opts.insert("trigger_tokens".to_string(), serde_json::json!(tokens));
        }
        if let Some(tokens) = target_tokens {
            opts.insert("target_tokens".to_string(), serde_json::json!(tokens));
        }
        self.with_extra("context_window_compression", Value::Object(opts))
    }

    /// Sets one key in `extra`, keeping the others; a non-object `extra` is replaced.
    fn with_extra(mut self, key: &str, value: Value) -> Self {
        let mut extra = match self.extra.take() {
            Some(Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        };
        extra.insert(key.to_string(), value);
        self.extra = Some(Value::Object(extra));
        self
    }

    /// Let the model proactively ignore irrelevant audio. Only honored by
    /// Gemini Live models whose capabilities include it; a no-op for other
    /// providers/models.
    pub fn with_proactive_audio(mut self, enabled: bool) -> Self {
        self.proactive_audio = Some(enabled);
        self
    }

    /// Set cached content resource.
    pub fn with_cached_content(mut self, content: impl Into<String>) -> Self {
        self.cached_content = Some(content.into());
        self
    }

    /// Set the interruption detection mode.
    ///
    /// See [`InterruptionDetection`] for details on each variant.
    pub fn with_interruption_detection(mut self, mode: InterruptionDetection) -> Self {
        self.interruption_detection = Some(mode);
        self
    }

    /// Enable automatic interruption detection.
    ///
    /// The session will detect user speech onset and cancel the current
    /// agent audio output automatically.
    pub fn with_automatic_interruption(self) -> Self {
        self.with_interruption_detection(InterruptionDetection::Automatic)
    }
}

/// Builder for RealtimeConfig.
#[derive(Debug, Clone, Default)]
pub struct RealtimeConfigBuilder {
    config: RealtimeConfig,
}

impl RealtimeConfigBuilder {
    /// Create a new builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the model.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.config.model = Some(model.into());
        self
    }

    /// Set the system instruction.
    pub fn instruction(mut self, instruction: impl Into<String>) -> Self {
        self.config.instruction = Some(instruction.into());
        self
    }

    /// Set the voice.
    pub fn voice(mut self, voice: impl Into<String>) -> Self {
        self.config.voice = Some(voice.into());
        self
    }

    /// Pin the RFC 5646 output language for the session.
    pub fn language(mut self, language: LanguageCode) -> Self {
        self.config = self.config.with_language(language);
        self
    }

    /// Pin the output language from a string, validating it as RFC 5646.
    ///
    /// # Errors
    ///
    /// Returns [`LanguageCodeError`] when `language` is not a structurally
    /// valid tag.
    pub fn try_language(mut self, language: &str) -> std::result::Result<Self, LanguageCodeError> {
        self.config = self.config.try_with_language(language)?;
        Ok(self)
    }

    /// Set whether the provider may resume the session after a disconnect.
    pub fn session_resumption(mut self, enabled: bool) -> Self {
        self.config = self.config.with_session_resumption(enabled);
        self
    }

    /// Enable VAD.
    pub fn vad_enabled(mut self, enabled: bool) -> Self {
        if enabled {
            self.config.turn_detection = Some(VadConfig::server_vad());
        } else {
            self.config.turn_detection = Some(VadConfig::disabled());
        }
        self
    }

    /// Set VAD configuration.
    pub fn vad(mut self, vad: VadConfig) -> Self {
        self.config.turn_detection = Some(vad);
        self
    }

    /// Add a tool.
    pub fn tool(mut self, tool: ToolDefinition) -> Self {
        self.config.tools.get_or_insert_with(Vec::new).push(tool);
        self
    }

    /// Set temperature.
    pub fn temperature(mut self, temp: f32) -> Self {
        self.config.temperature = Some(temp);
        self
    }

    /// Set cached content resource.
    pub fn cached_content(mut self, content: impl Into<String>) -> Self {
        self.config.cached_content = Some(content.into());
        self
    }

    /// Set the interruption detection mode.
    pub fn interruption_detection(mut self, mode: InterruptionDetection) -> Self {
        self.config.interruption_detection = Some(mode);
        self
    }

    /// Build the configuration.
    pub fn build(self) -> RealtimeConfig {
        self.config
    }
}
