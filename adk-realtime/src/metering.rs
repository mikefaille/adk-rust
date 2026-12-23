//! Realtime usage and spend.
//!
//! A provider reports what one response cost in tokens when the response ends: OpenAI in
//! `response.done` under `response.usage`, Gemini Live in the server message's
//! `usageMetadata`. [`RealtimeUsage::from_response`] reads either form from the
//! [`ResponseDone`](crate::events::ServerEvent::ResponseDone) payload,
//! [`RealtimeUsage::to_usage_metadata`] renders it as the [`UsageMetadata`] the rest of
//! ADK reports, and [`RealtimePricing`] prices it.
//!
//! The runners and `RealtimeAgent` meter every response in the run's
//! [`adk_core::SpendLedger`] the way `LlmAgent` meters a model call: a hold
//! for the run's [`LlmSpendEstimate`](adk_core::LlmSpendEstimate) is reserved when the
//! response starts, and the priced cost — or the estimate, without pricing — is committed
//! when it ends. A refused hold ends the session with
//! [`crate::error::RealtimeError::SpendRefused`].

use std::sync::Arc;

use adk_core::{
    LlmResponse, ModelCallScope, ModelSpendHold, RunConfig, SpendKey, SpendLedger, UsageMetadata,
    vendor_for_model,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{RealtimeError, Result};
use crate::events::Usage as EventUsage;

/// Token usage one realtime response reported.
///
/// # Example
///
/// ```rust
/// use adk_realtime::metering::RealtimeUsage;
/// use serde_json::json;
///
/// let done = json!({ "response": { "usage": {
///     "total_tokens": 30, "input_tokens": 20, "output_tokens": 10,
///     "input_token_details": { "text_tokens": 12, "audio_tokens": 8, "cached_tokens": 0 },
///     "output_token_details": { "text_tokens": 4, "audio_tokens": 6 }
/// } } });
/// let usage = RealtimeUsage::from_response(&done).unwrap();
/// assert_eq!((usage.input_tokens, usage.output_tokens, usage.total_tokens), (20, 10, 30));
/// assert_eq!(usage.output_audio_tokens, Some(6));
///
/// let gemini = json!({ "usageMetadata": {
///     "promptTokenCount": 7, "responseTokenCount": 3, "totalTokenCount": 10,
///     "responseTokensDetails": [{ "modality": "AUDIO", "tokenCount": 3 }]
/// } });
/// let usage = RealtimeUsage::from_response(&gemini).unwrap();
/// assert_eq!((usage.input_tokens, usage.output_tokens, usage.total_tokens), (7, 3, 10));
/// assert_eq!(usage.output_audio_tokens, Some(3));
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RealtimeUsage {
    /// Tokens of the input the response was generated from.
    pub input_tokens: u32,
    /// Tokens the response generated.
    pub output_tokens: u32,
    /// Input and output together.
    pub total_tokens: u32,
    /// Input text tokens, when the provider breaks input down by modality.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_text_tokens: Option<u32>,
    /// Input audio tokens, when the provider breaks input down by modality.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_audio_tokens: Option<u32>,
    /// Input tokens served from the provider's cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u32>,
    /// Cached input text tokens, when the provider breaks cached input down by modality.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_text_input_tokens: Option<u32>,
    /// Cached input audio tokens, when the provider breaks cached input down by modality.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_audio_input_tokens: Option<u32>,
    /// Cached input image tokens, when the provider breaks cached input down by modality.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_image_input_tokens: Option<u32>,
    /// Output text tokens, when the provider breaks output down by modality.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_text_tokens: Option<u32>,
    /// Output audio tokens, when the provider breaks output down by modality.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_audio_tokens: Option<u32>,
    /// Connected audio-only session duration in seconds (e.g. `gemini-live-duplex-1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_seconds: Option<u32>,
    /// Connected audio+video session duration in seconds (e.g. `gemini-live-duplex-1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_video_seconds: Option<u32>,
}

fn count(value: Option<&Value>) -> Option<u32> {
    value.and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok())
}

impl RealtimeUsage {
    /// Reads the usage a `ResponseDone` payload carries: OpenAI's `response.usage` (or a
    /// bare `usage`), or Gemini's `usageMetadata`. `None` when the payload reports none.
    pub fn from_response(response: &Value) -> Option<Self> {
        if let Some(usage) =
            response.get("response").and_then(|r| r.get("usage")).or_else(|| response.get("usage"))
        {
            return Self::from_openai(usage);
        }
        response.get("usageMetadata").and_then(Self::from_gemini)
    }

    fn from_openai(usage: &Value) -> Option<Self> {
        let input_tokens = count(usage.get("input_tokens"));
        let output_tokens = count(usage.get("output_tokens"));
        let total_tokens = count(usage.get("total_tokens"));
        if input_tokens.is_none() && output_tokens.is_none() && total_tokens.is_none() {
            return None;
        }
        let input = usage.get("input_token_details");
        let output = usage.get("output_token_details");
        let input_tokens = input_tokens.unwrap_or(0);
        let output_tokens = output_tokens.unwrap_or(0);
        Some(Self {
            input_tokens,
            output_tokens,
            total_tokens: total_tokens.unwrap_or(input_tokens + output_tokens),
            input_text_tokens: count(input.and_then(|d| d.get("text_tokens"))),
            input_audio_tokens: count(input.and_then(|d| d.get("audio_tokens"))),
            cached_input_tokens: count(input.and_then(|d| d.get("cached_tokens"))),
            cached_text_input_tokens: None,
            cached_audio_input_tokens: None,
            cached_image_input_tokens: None,
            output_text_tokens: count(output.and_then(|d| d.get("text_tokens"))),
            output_audio_tokens: count(output.and_then(|d| d.get("audio_tokens"))),
            audio_seconds: None,
            audio_video_seconds: None,
        })
    }

    fn from_gemini(usage: &Value) -> Option<Self> {
        let input_tokens = count(usage.get("promptTokenCount"));
        let output_tokens = count(usage.get("responseTokenCount"))
            .or_else(|| count(usage.get("candidatesTokenCount")));
        let total_tokens = count(usage.get("totalTokenCount"));
        if input_tokens.is_none() && output_tokens.is_none() && total_tokens.is_none() {
            return None;
        }
        let modality = |details: Option<&Value>, modality: &str| -> Option<u32> {
            details.and_then(Value::as_array).and_then(|entries| {
                entries
                    .iter()
                    .find(|entry| entry.get("modality").and_then(Value::as_str) == Some(modality))
                    .and_then(|entry| count(entry.get("tokenCount")))
            })
        };
        let input = usage.get("promptTokensDetails");
        let cached = usage.get("cacheTokensDetails");
        let output = usage.get("responseTokensDetails");
        let input_tokens = input_tokens.unwrap_or(0);
        let output_tokens = output_tokens.unwrap_or(0);
        Some(Self {
            input_tokens,
            output_tokens,
            total_tokens: total_tokens.unwrap_or(input_tokens + output_tokens),
            input_text_tokens: modality(input, "TEXT"),
            input_audio_tokens: modality(input, "AUDIO"),
            cached_input_tokens: count(usage.get("cachedContentTokenCount")),
            cached_text_input_tokens: modality(cached, "TEXT"),
            cached_audio_input_tokens: modality(cached, "AUDIO"),
            cached_image_input_tokens: modality(cached, "IMAGE"),
            output_text_tokens: modality(output, "TEXT"),
            output_audio_tokens: modality(output, "AUDIO"),
            audio_seconds: None,
            audio_video_seconds: None,
        })
    }

    /// Reads the counts a provider-neutral [`Usage`](EventUsage) event
    /// carries. `None` when it reports neither token counts nor session duration.
    pub(crate) fn from_event_usage(usage: &EventUsage) -> Option<Self> {
        if usage.prompt_token_count.is_none()
            && usage.response_token_count.is_none()
            && usage.total_token_count.is_none()
            && usage.audio_seconds.is_none()
            && usage.audio_video_seconds.is_none()
        {
            return None;
        }
        let modality = |details: Option<&Vec<crate::events::ModalityTokenCount>>,
                        modality: &str|
         -> Option<u32> {
            details.and_then(|entries| {
                entries
                    .iter()
                    .find(|entry| {
                        entry
                            .modality
                            .as_deref()
                            .is_some_and(|reported| reported.eq_ignore_ascii_case(modality))
                    })
                    .and_then(|entry| entry.token_count)
            })
        };
        let input_tokens = usage.prompt_token_count.unwrap_or(0);
        let output_tokens = usage.response_token_count.unwrap_or(0);
        Some(Self {
            input_tokens,
            output_tokens,
            total_tokens: usage
                .total_token_count
                .unwrap_or_else(|| input_tokens.saturating_add(output_tokens)),
            input_text_tokens: modality(usage.prompt_tokens_details.as_ref(), "TEXT"),
            input_audio_tokens: modality(usage.prompt_tokens_details.as_ref(), "AUDIO"),
            cached_input_tokens: usage.cached_content_token_count,
            cached_text_input_tokens: modality(usage.cache_tokens_details.as_ref(), "TEXT"),
            cached_audio_input_tokens: modality(usage.cache_tokens_details.as_ref(), "AUDIO"),
            cached_image_input_tokens: modality(usage.cache_tokens_details.as_ref(), "IMAGE"),
            output_text_tokens: modality(usage.response_tokens_details.as_ref(), "TEXT"),
            output_audio_tokens: modality(usage.response_tokens_details.as_ref(), "AUDIO"),
            audio_seconds: usage.audio_seconds,
            audio_video_seconds: usage.audio_video_seconds,
        })
    }

    /// Returns `true` when `self` indicates a fresh session baseline reset relative to `prev`.
    ///
    /// Uses `self.total_tokens > 0` for aggregate token regression and `.zip()` on optional
    /// duration counters so omitting a field — or emitting explicit zero optional token
    /// fields alongside a duration-only heartbeat — never falsely triggers a reset.
    pub(crate) fn regressed_from(&self, prev: &Self) -> bool {
        let token_regressed = self.total_tokens > 0 && self.total_tokens < prev.total_tokens;
        let audio_regressed =
            self.audio_seconds.zip(prev.audio_seconds).is_some_and(|(cur, old)| cur < old);
        let audio_video_regressed = self
            .audio_video_seconds
            .zip(prev.audio_video_seconds)
            .is_some_and(|(cur, old)| cur < old);
        token_regressed || audio_regressed || audio_video_regressed
    }

    fn combine(
        self,
        other: Self,
        req: impl Fn(u32, u32) -> u32,
        opt: impl Fn(Option<u32>, Option<u32>) -> Option<u32>,
    ) -> Self {
        Self {
            input_tokens: req(self.input_tokens, other.input_tokens),
            output_tokens: req(self.output_tokens, other.output_tokens),
            total_tokens: req(self.total_tokens, other.total_tokens),
            input_text_tokens: opt(self.input_text_tokens, other.input_text_tokens),
            input_audio_tokens: opt(self.input_audio_tokens, other.input_audio_tokens),
            cached_input_tokens: opt(self.cached_input_tokens, other.cached_input_tokens),
            cached_text_input_tokens: opt(
                self.cached_text_input_tokens,
                other.cached_text_input_tokens,
            ),
            cached_audio_input_tokens: opt(
                self.cached_audio_input_tokens,
                other.cached_audio_input_tokens,
            ),
            cached_image_input_tokens: opt(
                self.cached_image_input_tokens,
                other.cached_image_input_tokens,
            ),
            output_text_tokens: opt(self.output_text_tokens, other.output_text_tokens),
            output_audio_tokens: opt(self.output_audio_tokens, other.output_audio_tokens),
            audio_seconds: opt(self.audio_seconds, other.audio_seconds),
            audio_video_seconds: opt(self.audio_video_seconds, other.audio_video_seconds),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum CumulativeStep {
    NoChange,
    ResetEmpty { next_watermark: RealtimeUsage },
    Billable { delta: RealtimeUsage, next_watermark: RealtimeUsage },
}

impl RealtimeUsage {
    /// Single-pass transition over the product-poset cumulative watermark.
    ///
    /// Replaces separate regression booleans and join calls so callers cannot
    /// drop a zero-valued session reset or recompute `regressed_from`.
    pub(crate) fn step_cumulative(self, previous: Option<Self>) -> CumulativeStep {
        let Some(prev) = previous else {
            return if self.is_zero() {
                CumulativeStep::NoChange
            } else {
                CumulativeStep::Billable { delta: self, next_watermark: self }
            };
        };
        if self.regressed_from(&prev) {
            return if self.is_zero() {
                CumulativeStep::ResetEmpty { next_watermark: self }
            } else {
                CumulativeStep::Billable { delta: self, next_watermark: self }
            };
        }
        let delta = self.combine(prev, u32::saturating_sub, |cur, old| {
            cur.map(|c| c.saturating_sub(old.unwrap_or(0)))
        });
        if delta.is_zero() {
            return CumulativeStep::NoChange;
        }
        let next_watermark = self.combine(prev, u32::max, |cur, old| match (cur, old) {
            (Some(c), Some(o)) => Some(c.max(o)),
            (cur, old) => cur.or(old),
        });
        CumulativeStep::Billable { delta, next_watermark }
    }

    /// Compute the billable delta against `watermark` and advance `watermark`
    /// via [`Self::step_cumulative`].
    ///
    /// When `current` regresses to a zero-valued reset report (for example,
    /// `audio_seconds: Some(0)` after a prior session reached `Some(30)`),
    /// returns `None` while still resetting `watermark` to `Some(current)` so
    /// the next non-zero report in the new session bills from zero instead of
    /// subtracting the prior session's high-water mark.
    pub(crate) fn apply_cumulative(watermark: &mut Option<Self>, current: Self) -> Option<Self> {
        match current.step_cumulative(*watermark) {
            CumulativeStep::NoChange => None,
            CumulativeStep::ResetEmpty { next_watermark } => {
                *watermark = Some(next_watermark);
                None
            }
            CumulativeStep::Billable { delta, next_watermark } => {
                *watermark = Some(next_watermark);
                Some(delta)
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn cumulative_delta(self, previous: Option<Self>) -> Option<Self> {
        match self.step_cumulative(previous) {
            CumulativeStep::Billable { delta, .. } => Some(delta),
            CumulativeStep::NoChange | CumulativeStep::ResetEmpty { .. } => None,
        }
    }

    pub(crate) fn saturating_add(self, other: Self) -> Self {
        self.combine(other, u32::saturating_add, |a, b| match (a, b) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (a, b) => a.or(b),
        })
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.input_tokens == 0
            && self.output_tokens == 0
            && self.total_tokens == 0
            && [
                self.input_text_tokens,
                self.input_audio_tokens,
                self.cached_input_tokens,
                self.cached_text_input_tokens,
                self.cached_audio_input_tokens,
                self.cached_image_input_tokens,
                self.output_text_tokens,
                self.output_audio_tokens,
                self.audio_seconds,
                self.audio_video_seconds,
            ]
            .into_iter()
            .all(|count| count.is_none_or(|count| count == 0))
    }

    /// The usage as the [`UsageMetadata`] ADK events carry, priced at `cost_usd` when known.
    pub fn to_usage_metadata(&self, cost_usd: Option<f64>) -> UsageMetadata {
        let signed = |n: u32| i32::try_from(n).unwrap_or(i32::MAX);
        UsageMetadata {
            prompt_token_count: signed(self.input_tokens),
            candidates_token_count: signed(self.output_tokens),
            total_token_count: signed(self.total_tokens),
            cache_read_input_token_count: self.cached_input_tokens.map(signed),
            audio_input_token_count: self.input_audio_tokens.map(signed),
            audio_output_token_count: self.output_audio_tokens.map(signed),
            cost: cost_usd,
            provider_usage: serde_json::to_value(self).ok(),
            ..UsageMetadata::default()
        }
    }
}

/// Prices for realtime tokens, in micro-USD per million tokens of each kind.
///
/// Without a modality breakdown, input tokens are priced as text input and output tokens
/// as text output.
///
/// # Example
///
/// ```rust
/// use adk_realtime::metering::{RealtimePricing, RealtimeUsage};
///
/// let pricing = RealtimePricing {
///     input_text_micro_usd_per_million: 4_000_000,
///     output_text_micro_usd_per_million: 16_000_000,
///     ..RealtimePricing::default()
/// };
/// let usage = RealtimeUsage { input_tokens: 1_000_000, output_tokens: 500_000, ..Default::default() };
/// assert_eq!(pricing.cost_micro_usd(&usage), 12_000_000);
/// assert_eq!(pricing.cost_usd(&usage), 12.0);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RealtimePricing {
    /// Price of input text tokens.
    pub input_text_micro_usd_per_million: u64,
    /// Price of input audio tokens.
    pub input_audio_micro_usd_per_million: u64,
    /// Price of cached input tokens.
    pub cached_input_micro_usd_per_million: u64,
    /// Price of output text tokens.
    pub output_text_micro_usd_per_million: u64,
    /// Price of output audio tokens.
    pub output_audio_micro_usd_per_million: u64,
    /// Price of connected audio-only session duration, in micro-USD per second
    /// (e.g. `$0.09/min` = `1_500` micro-USD/s for `gemini-live-duplex-1`).
    #[serde(default)]
    pub audio_second_micro_usd: u64,
    /// Price of connected audio+video session duration, in micro-USD per second
    /// (e.g. `$0.105/min` = `1_750` micro-USD/s for `gemini-live-duplex-1`).
    #[serde(default)]
    pub audio_video_second_micro_usd: u64,
}

impl RealtimePricing {
    /// Gemini Live 1 (`models/gemini-live-1`, GA).
    ///
    /// Text input $0.75/MTok, audio input $3.00/MTok, cached text $0.0375/MTok,
    /// text output $4.50/MTok, audio output $12.00/MTok.
    pub const GEMINI_LIVE_1: Self = Self {
        input_text_micro_usd_per_million: 750_000,
        input_audio_micro_usd_per_million: 3_000_000,
        cached_input_micro_usd_per_million: 37_500,
        output_text_micro_usd_per_million: 4_500_000,
        output_audio_micro_usd_per_million: 12_000_000,
        audio_second_micro_usd: 0,
        audio_video_second_micro_usd: 0,
    };

    /// Gemini Live Duplex 1 (`models/gemini-live-duplex-1`, full-duplex).
    ///
    /// Connected session time: $0.09/min audio-only (`1_500` micro-USD/s),
    /// $0.105/min audio+video (`1_750` micro-USD/s).
    /// Background thinking tokens: input $1.50/MTok, cached $0.075/MTok,
    /// output $7.50/MTok.
    pub const GEMINI_LIVE_DUPLEX_1: Self = Self {
        input_text_micro_usd_per_million: 1_500_000,
        input_audio_micro_usd_per_million: 0,
        cached_input_micro_usd_per_million: 75_000,
        output_text_micro_usd_per_million: 7_500_000,
        output_audio_micro_usd_per_million: 0,
        audio_second_micro_usd: 1_500,
        audio_video_second_micro_usd: 1_750,
    };

    /// The cost of `usage` in micro-USD, rounded up per token kind plus exact
    /// per-second session duration charges.
    pub fn cost_micro_usd(&self, usage: &RealtimeUsage) -> u64 {
        let priced =
            |tokens: u32, price: u64| u64::from(tokens).saturating_mul(price).div_ceil(1_000_000);
        let cached = usage.cached_input_tokens.unwrap_or(0);
        let (input_text, input_audio) = match (usage.input_text_tokens, usage.input_audio_tokens) {
            (None, None) => (usage.input_tokens.saturating_sub(cached), 0),
            (text, audio) => {
                if usage.cached_text_input_tokens.is_some()
                    || usage.cached_audio_input_tokens.is_some()
                {
                    (
                        text.unwrap_or(0)
                            .saturating_sub(usage.cached_text_input_tokens.unwrap_or(0)),
                        audio
                            .unwrap_or(0)
                            .saturating_sub(usage.cached_audio_input_tokens.unwrap_or(0)),
                    )
                } else {
                    (text.unwrap_or(0).saturating_sub(cached), audio.unwrap_or(0))
                }
            }
        };
        let (output_text, output_audio) =
            match (usage.output_text_tokens, usage.output_audio_tokens) {
                (None, None) => (usage.output_tokens, 0),
                (text, audio) => (text.unwrap_or(0), audio.unwrap_or(0)),
            };
        let audio_duration =
            u64::from(usage.audio_seconds.unwrap_or(0)).saturating_mul(self.audio_second_micro_usd);
        let audio_video_duration = u64::from(usage.audio_video_seconds.unwrap_or(0))
            .saturating_mul(self.audio_video_second_micro_usd);
        priced(input_text, self.input_text_micro_usd_per_million)
            .saturating_add(priced(input_audio, self.input_audio_micro_usd_per_million))
            .saturating_add(priced(cached, self.cached_input_micro_usd_per_million))
            .saturating_add(priced(output_text, self.output_text_micro_usd_per_million))
            .saturating_add(priced(output_audio, self.output_audio_micro_usd_per_million))
            .saturating_add(audio_duration)
            .saturating_add(audio_video_duration)
    }

    /// The cost of `usage` in USD.
    pub fn cost_usd(&self, usage: &RealtimeUsage) -> f64 {
        self.cost_micro_usd(usage) as f64 / 1_000_000.0
    }
}

#[derive(Debug, Clone, Copy)]
struct PendingIncrementalUsage {
    usage: RealtimeUsage,
    cost_micro_usd: Option<u64>,
}

#[derive(Debug, Default)]
struct CumulativeBaselineState {
    last_reconnected_epoch: u64,
    last_usage: Option<RealtimeUsage>,
    /// Unsettled incremental usage carried forward across a transient spend-ledger
    /// commit failure so non-cumulative usage reports are never silently lost.
    /// Each report's cost is computed before merging so optional modality
    /// breakdowns cannot distort fallback pricing across retries.
    pending_incremental: Option<PendingIncrementalUsage>,
}

/// Meters the responses of one session in the run's spend ledger.
pub(crate) struct ResponseMeter {
    ledger: Arc<dyn SpendLedger>,
    key: SpendKey,
    estimate_micro_usd: u64,
    pricing: Option<RealtimePricing>,
    provider: String,
    hold: tokio::sync::Mutex<Option<ModelSpendHold>>,
    /// Last Gemini session-cumulative report settled by this meter, paired with
    /// the monotonic non-resumed reconnection epoch it belongs to.
    cumulative_state: tokio::sync::Mutex<CumulativeBaselineState>,
}

impl std::fmt::Debug for ResponseMeter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResponseMeter")
            .field("key", &self.key)
            .field("estimate_micro_usd", &self.estimate_micro_usd)
            .field("pricing", &self.pricing)
            .finish_non_exhaustive()
    }
}

impl ResponseMeter {
    /// A meter for responses of `model_id` made on behalf of the run `config` describes,
    /// attributed to `org` and the agent named `agent_name`. `None` when the run has no
    /// spend ledger.
    pub(crate) fn for_run(
        config: &RunConfig,
        org: &str,
        agent_name: &str,
        model_id: &str,
        pricing: Option<RealtimePricing>,
    ) -> Option<Self> {
        let ledger = config.spend_ledger.clone()?;
        let key = ModelCallScope::for_run(config, org, agent_name).spend_key(model_id)?;
        Some(Self {
            ledger,
            key,
            estimate_micro_usd: config.llm_spend_estimate.unwrap_or_default().per_call_micro_usd,
            pricing,
            provider: vendor_for_model(model_id).to_string(),
            hold: tokio::sync::Mutex::new(None),
            cumulative_state: tokio::sync::Mutex::new(CumulativeBaselineState::default()),
        })
    }

    /// Syncs the meter to the active generation's reconnection epoch before events are polled.
    ///
    /// Idempotent while `epoch` stays at or below the highest seen epoch (preserving `last_usage`
    /// across `Resumed` rotations), and when `epoch` advances clears `last_usage` and releases
    /// any orphaned open hold from the dead session so the fresh session's first cumulative usage
    /// report is billed in full instead of diffed against the prior session.
    pub(crate) async fn sync_reconnected_epoch(&self, epoch: u64) {
        let advanced = {
            let mut state = self.cumulative_state.lock().await;
            if epoch > state.last_reconnected_epoch {
                state.last_reconnected_epoch = epoch;
                state.last_usage = None;
                true
            } else {
                false
            }
        };
        if advanced {
            // Drop `cumulative_state` lock first, then release any un-settled hold opened on
            // the prior session before it dropped.
            self.abandon().await;
        }
    }

    /// Reserves the hold for a response that is starting. A hold already open — a second
    /// start before the first end, as an interruption produces — is kept.
    ///
    /// # Errors
    ///
    /// [`RealtimeError::SpendRefused`] when the ledger refuses the reservation.
    pub(crate) async fn begin_response(&self) -> Result<()> {
        let mut slot = self.hold.lock().await;
        if slot.is_some() {
            return Ok(());
        }
        *slot = Some(self.reserve().await?);
        Ok(())
    }

    /// Settles the open hold with what `response` reports, opening one first when the
    /// provider sent no start event (Gemini Live). Returns the usage the response reported.
    ///
    /// # Errors
    ///
    /// [`RealtimeError::SpendRefused`] when a hold had to be opened here and the ledger
    /// refused it: the response already happened, so the caller ends the session.
    pub(crate) async fn end_response(&self, response: &Value) -> Result<Option<UsageMetadata>> {
        if response.get("usageDeferred").and_then(Value::as_bool) == Some(true) {
            // Live Interactions reports turn/session usage via standalone
            // `ServerEvent::Usage` events; keep the open hold for `end_usage`
            // (or `flush_and_abandon` on session close) instead of committing
            // an estimate here and opening a second hold on the next `Usage`.
            return Ok(None);
        }
        let is_cumulative =
            response.get("usageMetadata").is_some() && self.provider.eq_ignore_ascii_case("gemini");
        self.settle_usage(RealtimeUsage::from_response(response), is_cumulative).await
    }

    /// Settles a standalone usage event. Reports with no billable delta do not
    /// open or consume a hold.
    ///
    /// # Errors
    ///
    /// [`RealtimeError::SpendRefused`] when a hold had to be opened here and the ledger
    /// refused it: the response already happened, so the caller ends the session.
    pub(crate) async fn end_usage(&self, usage: &EventUsage) -> Result<Option<UsageMetadata>> {
        let Some(parsed) = RealtimeUsage::from_event_usage(usage) else {
            return Ok(None);
        };
        let is_cumulative = usage.cumulative && self.provider.eq_ignore_ascii_case("gemini");
        self.settle_usage(Some(parsed), is_cumulative).await
    }

    async fn settle_usage(
        &self,
        reported: Option<RealtimeUsage>,
        is_cumulative: bool,
    ) -> Result<Option<UsageMetadata>> {
        let mut state_guard: Option<tokio::sync::MutexGuard<'_, CumulativeBaselineState>> = None;
        let mut next_cumulative_watermark = None;
        let mut incremental_to_retry = None;
        let mut precomputed_cost_micro_usd: Option<u64> = None;
        // Empirical wire contract: cumulative (`interaction.status_update` /
        // `completed` / `cancelled`) and incremental (`usage_update` / OpenAI
        // per-response usage) reports are mutually exclusive per session.
        // Mixing both modes on one `ResponseMeter` is unsupported because
        // `last_usage` only tracks cumulative watermarks.
        let usage = match reported {
            Some(current) if is_cumulative => {
                let mut guard = self.cumulative_state.lock().await;
                match current.step_cumulative(guard.last_usage) {
                    CumulativeStep::Billable { delta, next_watermark } => {
                        state_guard = Some(guard);
                        next_cumulative_watermark = Some(next_watermark);
                        Some(delta)
                    }
                    CumulativeStep::ResetEmpty { next_watermark } => {
                        // Zero-valued regression report (e.g. new session starting at
                        // `audio_seconds: Some(0)`): nothing to settle yet, but clear
                        // the prior session watermark so the next report bills in full.
                        guard.last_usage = Some(next_watermark);
                        return Ok(None);
                    }
                    CumulativeStep::NoChange => return Ok(None),
                }
            }
            Some(current) => {
                let guard = self.cumulative_state.lock().await;
                let current_cost = self.pricing.map(|pricing| pricing.cost_micro_usd(&current));
                let pending = match guard.pending_incremental {
                    Some(prev) => PendingIncrementalUsage {
                        usage: prev.usage.saturating_add(current),
                        cost_micro_usd: prev
                            .cost_micro_usd
                            .zip(current_cost)
                            .map(|(a, b)| a.saturating_add(b)),
                    },
                    None => {
                        PendingIncrementalUsage { usage: current, cost_micro_usd: current_cost }
                    }
                };
                if pending.usage.is_zero() {
                    return Ok(None);
                }
                state_guard = Some(guard);
                precomputed_cost_micro_usd = pending.cost_micro_usd;
                incremental_to_retry = Some(pending);
                Some(pending.usage)
            }
            None => None,
        };
        let mut hold = match self.hold.lock().await.take() {
            Some(hold) => hold,
            None => self.reserve().await?,
        };
        let metadata = usage.map(|usage| {
            let cost_usd = precomputed_cost_micro_usd
                .map(|micro| micro as f64 / 1_000_000.0)
                .or_else(|| self.pricing.map(|pricing| pricing.cost_usd(&usage)));
            usage.to_usage_metadata(cost_usd)
        });
        let observed = LlmResponse {
            usage_metadata: metadata.clone(),
            provider: Some(self.provider.clone()),
            ..LlmResponse::default()
        };
        hold.observe(&observed);
        // Hold `state_guard` across `try_settle().await` so concurrent responses cannot race
        // baseline or retry-buffer updates. On ledger failure, retain either the prior cumulative
        // baseline or the merged incremental pending usage and warn instead of failing the stream:
        // the next report retries the unsettled tokens without double-emitting usage metadata.
        match hold.try_settle().await {
            Ok(_) => {
                if let Some(guard) = state_guard.as_mut() {
                    if let Some(next_watermark) = next_cumulative_watermark {
                        guard.last_usage = Some(next_watermark);
                    }
                    if incremental_to_retry.is_some() {
                        guard.pending_incremental = None;
                    }
                }
            }
            Err(error) => {
                if let (Some(guard), Some(pending)) = (state_guard.as_mut(), incremental_to_retry) {
                    guard.pending_incremental = Some(pending);
                }
                tracing::warn!(
                    error = %error.diagnostics(),
                    cumulative = is_cumulative,
                    "spend ledger commit failed; retaining unsettled realtime usage for retry"
                );
                return Ok(None);
            }
        }
        Ok(metadata)
    }

    /// Releases a hold left open when the session ends without a done event.
    ///
    /// Executes `hold.settle()` on a spawned task so cancelling the caller mid-await
    /// cannot drop `ModelSpendHold` between taking the slot and completing release.
    pub(crate) async fn abandon(&self) {
        if let Some(hold) = self.hold.lock().await.take() {
            let _ = tokio::spawn(async move {
                hold.settle().await;
            })
            .await;
        }
    }

    /// Retries any retained unsettled incremental usage on session close, then
    /// releases any remaining open hold without billing an unused estimate.
    ///
    /// Intentionally separate from [`Self::abandon`] so `sync_reconnected_epoch`
    /// only releases orphaned holds without flushing mid-session retry buffers.
    pub(crate) async fn flush_and_abandon(&self) {
        let pending = self.cumulative_state.lock().await.pending_incremental.take();
        if let Some(pending) = pending
            && !pending.usage.is_zero()
        {
            let hold = match self.hold.lock().await.take() {
                Some(hold) => Some(hold),
                None => self.reserve().await.ok(),
            };
            if let Some(mut hold) = hold {
                let cost_usd = pending
                    .cost_micro_usd
                    .map(|micro| micro as f64 / 1_000_000.0)
                    .or_else(|| self.pricing.map(|pricing| pricing.cost_usd(&pending.usage)));
                let metadata = pending.usage.to_usage_metadata(cost_usd);
                let observed = LlmResponse {
                    usage_metadata: Some(metadata),
                    provider: Some(self.provider.clone()),
                    ..LlmResponse::default()
                };
                hold.observe(&observed);
                match tokio::spawn(async move { hold.try_settle().await }).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(
                            error = %error.diagnostics(),
                            "final spend ledger flush failed during session close"
                        );
                    }
                    Err(join_err) => {
                        tracing::warn!(
                            cancelled = join_err.is_cancelled(),
                            panicked = join_err.is_panic(),
                            "final spend ledger flush task did not complete during session close"
                        );
                    }
                }
            }
        }
        self.abandon().await;
    }

    async fn reserve(&self) -> Result<ModelSpendHold> {
        ModelSpendHold::reserve(self.ledger.clone(), self.key.clone(), self.estimate_micro_usd)
            .await
            .map_err(|error| RealtimeError::SpendRefused(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adk_core::{InMemorySpendLedger, SpendLimits, SpendPeriod};
    use serde_json::json;

    fn openai_done() -> Value {
        json!({ "response": { "usage": {
            "total_tokens": 30, "input_tokens": 20, "output_tokens": 10,
            "input_token_details": { "text_tokens": 12, "audio_tokens": 8, "cached_tokens": 2 },
            "output_token_details": { "text_tokens": 4, "audio_tokens": 6 }
        } } })
    }

    #[test]
    fn a_payload_without_usage_reports_none() {
        assert_eq!(RealtimeUsage::from_response(&json!({ "response": { "id": "r" } })), None);
        assert_eq!(RealtimeUsage::from_response(&json!({ "serverContent": {} })), None);
    }

    #[test]
    fn usage_metadata_carries_the_counts_and_the_breakdown() {
        let usage = RealtimeUsage::from_response(&openai_done()).unwrap();
        let metadata = usage.to_usage_metadata(Some(0.5));
        assert_eq!(metadata.prompt_token_count, 20);
        assert_eq!(metadata.candidates_token_count, 10);
        assert_eq!(metadata.total_token_count, 30);
        assert_eq!(metadata.cache_read_input_token_count, Some(2));
        assert_eq!(metadata.audio_input_token_count, Some(8));
        assert_eq!(metadata.audio_output_token_count, Some(6));
        assert_eq!(metadata.cost, Some(0.5));
    }

    #[test]
    fn pricing_uses_the_breakdown_when_present() {
        let usage = RealtimeUsage::from_response(&openai_done()).unwrap();
        let pricing = RealtimePricing {
            input_text_micro_usd_per_million: 1_000_000,
            input_audio_micro_usd_per_million: 2_000_000,
            cached_input_micro_usd_per_million: 500_000,
            output_text_micro_usd_per_million: 3_000_000,
            output_audio_micro_usd_per_million: 4_000_000,
            ..RealtimePricing::default()
        };
        // 10 text (12 minus 2 cached) + 8 audio + 2 cached + 4 text + 6 audio.
        assert_eq!(pricing.cost_micro_usd(&usage), 10 + 16 + 1 + 12 + 24);
    }

    #[tokio::test]
    async fn a_response_is_committed_under_the_run_key() {
        let ledger = Arc::new(InMemorySpendLedger::new(SpendLimits::new()));
        let config = RunConfig::builder().spend_ledger(ledger.clone()).build();
        let pricing = RealtimePricing {
            input_text_micro_usd_per_million: 1_000_000,
            output_text_micro_usd_per_million: 1_000_000,
            ..RealtimePricing::default()
        };
        let meter =
            ResponseMeter::for_run(&config, "voice", "agent", "gpt-realtime", Some(pricing))
                .unwrap();
        meter.begin_response().await.unwrap();
        let usage = meter
            .end_response(
                &json!({ "usage": { "input_tokens": 1_000_000, "output_tokens": 2_000_000 } }),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(usage.cost, Some(3.0));
        let key = SpendKey::org("voice").with_vendor("openai");
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 3_000_000);
    }

    #[tokio::test]
    async fn without_pricing_the_estimate_is_committed_and_a_cap_refuses() {
        let limits = SpendLimits::new().limit(SpendKey::org("voice"), 60_000);
        let ledger = Arc::new(InMemorySpendLedger::new(limits));
        let config = RunConfig::builder().spend_ledger(ledger.clone()).build();
        let meter = ResponseMeter::for_run(&config, "voice", "agent", "gemini-live", None).unwrap();
        // No start event: the hold opens and settles at the end, committing the estimate.
        meter.end_response(&json!({ "usageMetadata": { "totalTokenCount": 5 } })).await.unwrap();
        let key = SpendKey::org("voice").with_vendor("gemini");
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 50_000);
        let refused = meter.begin_response().await.unwrap_err();
        assert!(matches!(refused, RealtimeError::SpendRefused(_)), "{refused}");
    }

    fn event_usage(prompt: u32, response: u32, total: u32) -> crate::events::Usage {
        crate::events::Usage {
            prompt_token_count: Some(prompt),
            response_token_count: Some(response),
            total_token_count: Some(total),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn gemini_incremental_usage_settles_without_baseline_subtraction() {
        let ledger = Arc::new(InMemorySpendLedger::new(SpendLimits::new()));
        let config = RunConfig::builder().spend_ledger(ledger.clone()).build();
        let pricing = RealtimePricing {
            input_text_micro_usd_per_million: 1_000_000,
            input_audio_micro_usd_per_million: 2_000_000,
            cached_input_micro_usd_per_million: 100_000,
            output_text_micro_usd_per_million: 1_000_000,
            output_audio_micro_usd_per_million: 1_000_000,
            ..RealtimePricing::default()
        };
        let meter =
            ResponseMeter::for_run(&config, "voice", "agent", "gemini-live-1", Some(pricing))
                .unwrap();
        let key = SpendKey::org("voice").with_vendor("gemini");

        let turn1 = crate::events::Usage {
            prompt_token_count: Some(1_000_000),
            response_token_count: Some(500_000),
            total_token_count: Some(1_500_000),
            cumulative: false,
            ..Default::default()
        };
        let first = meter.end_usage(&turn1).await.unwrap().unwrap();
        assert_eq!(first.total_token_count, 1_500_000);
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 1_500_000);

        // Second incremental turn has identical per-turn counts — must settle in full, not as 0 delta.
        let second = meter.end_usage(&turn1).await.unwrap().unwrap();
        assert_eq!(second.total_token_count, 1_500_000);
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 3_000_000);
    }

    #[test]
    fn event_usage_extracts_modality_split_cached_counts() {
        use crate::events::ModalityTokenCount;

        let ev = crate::events::Usage {
            prompt_token_count: Some(5_216),
            response_token_count: Some(170),
            total_token_count: Some(5_386),
            cached_content_token_count: Some(3_098),
            prompt_tokens_details: Some(vec![
                ModalityTokenCount { modality: Some("text".into()), token_count: Some(4_176) },
                ModalityTokenCount { modality: Some("audio".into()), token_count: Some(1_040) },
            ]),
            cache_tokens_details: Some(vec![
                ModalityTokenCount { modality: Some("text".into()), token_count: Some(2_978) },
                ModalityTokenCount { modality: Some("audio".into()), token_count: Some(120) },
            ]),
            response_tokens_details: Some(vec![
                ModalityTokenCount { modality: Some("text".into()), token_count: Some(24) },
                ModalityTokenCount { modality: Some("audio".into()), token_count: Some(146) },
            ]),
            cumulative: true,
            ..Default::default()
        };
        let parsed = RealtimeUsage::from_event_usage(&ev).expect("parsed usage");
        assert_eq!(parsed.cached_input_tokens, Some(3_098));
        assert_eq!(parsed.cached_text_input_tokens, Some(2_978));
        assert_eq!(parsed.cached_audio_input_tokens, Some(120));
        assert_eq!(parsed.cached_image_input_tokens, None);
    }

    #[test]
    fn cumulative_delta_treats_lower_total_as_new_session() {
        let previous = RealtimeUsage {
            input_tokens: 10,
            output_tokens: 5,
            total_tokens: 15,
            ..Default::default()
        };
        let current = RealtimeUsage {
            input_tokens: 2,
            output_tokens: 1,
            total_tokens: 3,
            ..Default::default()
        };

        assert_eq!(current.cumulative_delta(Some(previous)), Some(current));
    }

    #[test]
    fn cumulative_delta_keeps_newly_appearing_modality_counts() {
        // A bucket that first appears on a later report (cached tokens kicking
        // in, or the first audio bucket after a text-only turn) is real spend
        // at its own rate, not a missing baseline to discard.
        let previous = RealtimeUsage {
            input_tokens: 100,
            output_tokens: 50,
            total_tokens: 150,
            input_text_tokens: Some(100),
            ..Default::default()
        };
        let current = RealtimeUsage {
            input_tokens: 160,
            output_tokens: 80,
            total_tokens: 240,
            input_text_tokens: Some(120),
            input_audio_tokens: Some(40),
            cached_input_tokens: Some(30),
            output_audio_tokens: Some(25),
            ..Default::default()
        };

        let delta = current.cumulative_delta(Some(previous)).expect("delta must be reported");
        assert_eq!(delta.input_text_tokens, Some(20));
        assert_eq!(delta.input_audio_tokens, Some(40));
        assert_eq!(delta.cached_input_tokens, Some(30));
        assert_eq!(delta.output_audio_tokens, Some(25));
        // A bucket still absent stays absent, not zero-priced.
        assert_eq!(delta.output_text_tokens, None);
    }

    #[tokio::test]
    async fn gemini_cumulative_usage_settles_each_delta_once() {
        let ledger = Arc::new(InMemorySpendLedger::new(SpendLimits::new()));
        let config = RunConfig::builder().spend_ledger(ledger.clone()).build();
        let pricing = RealtimePricing {
            input_text_micro_usd_per_million: 1_000_000,
            output_text_micro_usd_per_million: 1_000_000,
            ..RealtimePricing::default()
        };
        let meter =
            ResponseMeter::for_run(&config, "voice", "agent", "gemini-4-live", Some(pricing))
                .unwrap();
        let key = SpendKey::org("voice").with_vendor("gemini");

        let first = meter
            .end_response(&json!({
                "usageMetadata": {
                    "promptTokenCount": 500_000,
                    "responseTokenCount": 250_000,
                    "totalTokenCount": 750_000
                }
            }))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.cost, Some(0.75));
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 750_000);

        let duplicate = meter.end_usage(&event_usage(500_000, 250_000, 750_000)).await.unwrap();
        assert!(duplicate.is_none());
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 750_000);

        let final_usage =
            meter.end_usage(&event_usage(1_000_000, 500_000, 1_500_000)).await.unwrap().unwrap();
        assert_eq!(final_usage.cost, Some(0.75));
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 1_500_000);
    }

    #[derive(Debug)]
    struct FlakyCommitLedger {
        inner: InMemorySpendLedger,
        fail_commit: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl SpendLedger for FlakyCommitLedger {
        async fn reserve(
            &self,
            key: &SpendKey,
            amount_micro_usd: u64,
        ) -> adk_core::Result<adk_core::ReservationId> {
            self.inner.reserve(key, amount_micro_usd).await
        }

        async fn commit(
            &self,
            id: adk_core::ReservationId,
            actual_micro_usd: u64,
        ) -> adk_core::Result<()> {
            if self.fail_commit.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(adk_core::AdkError::new(
                    adk_core::ErrorComponent::Realtime,
                    adk_core::ErrorCategory::Unavailable,
                    "spend.transient",
                    "transient ledger commit failure",
                ));
            }
            self.inner.commit(id, actual_micro_usd).await
        }

        async fn release(&self, id: adk_core::ReservationId) -> adk_core::Result<()> {
            self.inner.release(id).await
        }

        async fn spent(&self, key: &SpendKey, period: SpendPeriod) -> adk_core::Result<u64> {
            self.inner.spent(key, period).await
        }
    }

    #[tokio::test]
    async fn flaky_ledger_failure_retains_baseline_and_recovers_full_unsettled_delta() {
        let ledger = Arc::new(FlakyCommitLedger {
            inner: InMemorySpendLedger::new(SpendLimits::new()),
            fail_commit: std::sync::atomic::AtomicBool::new(true),
        });
        let config = RunConfig::builder().spend_ledger(ledger.clone()).build();
        let pricing = RealtimePricing {
            input_text_micro_usd_per_million: 1_000_000,
            output_text_micro_usd_per_million: 1_000_000,
            ..RealtimePricing::default()
        };
        let meter =
            ResponseMeter::for_run(&config, "voice", "agent", "gemini-4-live", Some(pricing))
                .unwrap();
        let key = SpendKey::org("voice").with_vendor("gemini");

        // Report 1 commits against a failing ledger: commit fails, so baseline must remain unset
        // and no usage metadata is emitted (preventing double-emission when retry succeeds).
        assert!(
            meter.end_usage(&event_usage(600_000, 400_000, 1_000_000)).await.unwrap().is_none()
        );
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 0);

        // Once the ledger recovers, report 2 must settle the full cumulative 2_500_000 tokens
        // (not 2_500_000 - 1_000_000 = 1_500_000).
        ledger.fail_commit.store(false, std::sync::atomic::Ordering::SeqCst);
        let settled =
            meter.end_usage(&event_usage(1_500_000, 1_000_000, 2_500_000)).await.unwrap().unwrap();
        assert_eq!(settled.total_token_count, 2_500_000);
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 2_500_000);
    }

    #[tokio::test]
    async fn sync_reconnected_epoch_ignores_stale_lower_epoch() {
        let key = SpendKey::org("voice").with_vendor("gemini");
        // Default per-call hold is 50_000 micro-USD: after `first` + `second` spend 100_000, only
        // 50_000 remains in the 150_000 cap, so `third` would fail unless `sync_reconnected_epoch(2)`
        // released the orphaned `begin_response()` hold.
        let ledger =
            Arc::new(InMemorySpendLedger::new(SpendLimits::new().limit(key.clone(), 150_000)));
        let config = RunConfig::builder().spend_ledger(ledger.clone()).build();
        let meter =
            ResponseMeter::for_run(&config, "voice", "agent", "gemini-4-live", None).unwrap();

        meter.sync_reconnected_epoch(1).await;
        let first = meter.end_usage(&event_usage(300, 200, 500)).await.unwrap().unwrap();
        assert_eq!(first.total_token_count, 500);

        // Open an in-flight hold (`ResponseCreated`), then verify:
        // 1) a stale epoch (0) neither wipes the baseline nor drops the hold,
        // 2) a newer epoch (2) abandons the orphaned hold (zero spent when no done arrived)
        //    and resets the cumulative baseline.
        meter.begin_response().await.unwrap();
        meter.sync_reconnected_epoch(0).await;
        let second = meter.end_usage(&event_usage(450, 350, 800)).await.unwrap().unwrap();
        assert_eq!(second.total_token_count, 300);

        meter.begin_response().await.unwrap();
        meter.sync_reconnected_epoch(2).await;
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 100_000);
        let third = meter.end_usage(&event_usage(450, 350, 800)).await.unwrap().unwrap();
        assert_eq!(third.total_token_count, 800);
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 150_000);
    }

    #[tokio::test]
    async fn flaky_ledger_failure_retains_pending_incremental_across_reconnect_and_recovers() {
        let ledger = Arc::new(FlakyCommitLedger {
            inner: InMemorySpendLedger::new(SpendLimits::new()),
            fail_commit: std::sync::atomic::AtomicBool::new(true),
        });
        let config = RunConfig::builder().spend_ledger(ledger.clone()).build();
        let pricing = RealtimePricing {
            input_text_micro_usd_per_million: 1_000_000,
            output_text_micro_usd_per_million: 1_000_000,
            ..RealtimePricing::default()
        };
        let meter =
            ResponseMeter::for_run(&config, "voice", "agent", "gemini-live-1", Some(pricing))
                .unwrap();
        let key = SpendKey::org("voice").with_vendor("gemini");

        let mut inc1 = event_usage(600_000, 400_000, 1_000_000);
        inc1.cumulative = false;
        assert!(meter.end_usage(&inc1).await.unwrap().is_none());
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 0);

        // Even if a non-resumed reconnect advances the epoch, unsettled incremental usage must
        // NOT be wiped out (only cumulative baselines belong to the old provider session).
        meter.sync_reconnected_epoch(1).await;

        ledger.fail_commit.store(false, std::sync::atomic::Ordering::SeqCst);
        let mut inc2 = event_usage(300_000, 200_000, 500_000);
        inc2.cumulative = false;
        let settled = meter.end_usage(&inc2).await.unwrap().unwrap();
        assert_eq!(settled.total_token_count, 1_500_000);
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 1_500_000);

        // Once settled, pending_incremental is cleared so report 3 settles only its own 250k.
        let mut inc3 = event_usage(150_000, 100_000, 250_000);
        inc3.cumulative = false;
        let third = meter.end_usage(&inc3).await.unwrap().unwrap();
        assert_eq!(third.total_token_count, 250_000);
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 1_750_000);
    }

    #[tokio::test]
    async fn pending_incremental_preserves_per_report_pricing_with_mixed_cached_details() {
        let ledger = Arc::new(FlakyCommitLedger {
            inner: InMemorySpendLedger::new(SpendLimits::new()),
            fail_commit: std::sync::atomic::AtomicBool::new(true),
        });
        let config = RunConfig::builder().spend_ledger(ledger.clone()).build();
        let pricing = RealtimePricing {
            input_text_micro_usd_per_million: 1_000_000,
            cached_input_micro_usd_per_million: 100_000,
            ..RealtimePricing::default()
        };
        let meter =
            ResponseMeter::for_run(&config, "voice", "agent", "gemini-live-1", Some(pricing))
                .unwrap();
        let key = SpendKey::org("voice").with_vendor("gemini");

        // Report A: 100_000 text tokens + 20_000 cached tokens, NO cached modality breakdown.
        // True cost = 80_000 uncached (80_000 uUSD) + 20_000 cached (2_000 uUSD) = 82_000 uUSD.
        let inc_a = EventUsage {
            prompt_token_count: Some(100_000),
            response_token_count: Some(0),
            total_token_count: Some(100_000),
            cached_content_token_count: Some(20_000),
            prompt_tokens_details: Some(vec![crate::events::ModalityTokenCount {
                modality: Some("TEXT".into()),
                token_count: Some(100_000),
            }]),
            cache_tokens_details: None,
            response_tokens_details: None,
            tool_use_prompt_token_count: None,
            tool_use_prompt_tokens_details: None,
            thoughts_token_count: None,
            audio_seconds: None,
            audio_video_seconds: None,
            cumulative: false,
        };
        assert!(meter.end_usage(&inc_a).await.unwrap().is_none());

        // Report B: same token counts WITH cached TEXT breakdown (20_000).
        // True combined cost = 2 * 82_000 = 164_000 uUSD (160k uncached + 40k cached),
        // NOT 180_000 + 4_000 = 184_000 uUSD from merging optional breakdowns first.
        ledger.fail_commit.store(false, std::sync::atomic::Ordering::SeqCst);
        let inc_b = EventUsage {
            cache_tokens_details: Some(vec![crate::events::ModalityTokenCount {
                modality: Some("TEXT".into()),
                token_count: Some(20_000),
            }]),
            ..inc_a
        };
        let settled = meter.end_usage(&inc_b).await.unwrap().unwrap();
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 164_000);
        assert_eq!(settled.cost, Some(0.164));
    }

    #[tokio::test]
    async fn flush_and_abandon_retries_pending_incremental_usage_on_close() {
        let ledger = Arc::new(FlakyCommitLedger {
            inner: InMemorySpendLedger::new(SpendLimits::new()),
            fail_commit: std::sync::atomic::AtomicBool::new(true),
        });
        let config = RunConfig::builder().spend_ledger(ledger.clone()).build();
        let pricing = RealtimePricing {
            input_text_micro_usd_per_million: 1_000_000,
            output_text_micro_usd_per_million: 1_000_000,
            ..RealtimePricing::default()
        };
        let meter =
            ResponseMeter::for_run(&config, "voice", "agent", "gemini-live-1", Some(pricing))
                .unwrap();
        let key = SpendKey::org("voice").with_vendor("gemini");

        let mut inc = event_usage(400_000, 100_000, 500_000);
        inc.cumulative = false;
        assert!(meter.end_usage(&inc).await.unwrap().is_none());
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 0);

        ledger.fail_commit.store(false, std::sync::atomic::Ordering::SeqCst);
        meter.flush_and_abandon().await;
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 500_000);

        // Calling flush_and_abandon again must not double-commit the flushed usage.
        meter.flush_and_abandon().await;
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 500_000);
    }

    #[test]
    fn duplex_and_live_1_pricing_constants_match_published_rates() {
        let audio_600s = RealtimeUsage { audio_seconds: Some(600), ..Default::default() };
        assert_eq!(RealtimePricing::GEMINI_LIVE_DUPLEX_1.cost_micro_usd(&audio_600s), 900_000);
        assert!((RealtimePricing::GEMINI_LIVE_DUPLEX_1.cost_usd(&audio_600s) - 0.90).abs() < 1e-9);

        let av_600s = RealtimeUsage { audio_video_seconds: Some(600), ..Default::default() };
        assert_eq!(RealtimePricing::GEMINI_LIVE_DUPLEX_1.cost_micro_usd(&av_600s), 1_050_000);

        let duplex_mixed = RealtimeUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            total_tokens: 2_000_000,
            cached_input_tokens: Some(1_000_000),
            audio_seconds: Some(600),
            ..Default::default()
        };
        // 0 uncached input + 1M cached ($0.075 = 75_000) + 1M output ($7.50 = 7_500_000) + 600s audio ($0.90 = 900_000).
        assert_eq!(
            RealtimePricing::GEMINI_LIVE_DUPLEX_1.cost_micro_usd(&duplex_mixed),
            75_000 + 7_500_000 + 900_000
        );

        let live_1 = RealtimeUsage {
            input_tokens: 2_000_000,
            output_tokens: 2_000_000,
            total_tokens: 4_000_000,
            input_text_tokens: Some(1_000_000),
            input_audio_tokens: Some(1_000_000),
            output_text_tokens: Some(1_000_000),
            output_audio_tokens: Some(1_000_000),
            ..Default::default()
        };
        assert_eq!(
            RealtimePricing::GEMINI_LIVE_1.cost_micro_usd(&live_1),
            750_000 + 3_000_000 + 4_500_000 + 12_000_000
        );
    }

    #[tokio::test]
    async fn interleaved_duration_and_token_reports_settle_exact_telescoping_spend() {
        let ledger = Arc::new(InMemorySpendLedger::new(SpendLimits::new()));
        let config = RunConfig::builder().spend_ledger(ledger.clone()).build();
        let meter = ResponseMeter::for_run(
            &config,
            "voice",
            "duplex-agent",
            "gemini-live-duplex-1",
            Some(RealtimePricing::GEMINI_LIVE_DUPLEX_1),
        )
        .unwrap();
        let key = SpendKey::org("voice").with_vendor("gemini");

        // 1. 15s duration-only heartbeat (0 tokens): 15 * 1_500 = 22_500 micro-USD.
        let r1 = EventUsage { audio_seconds: Some(15), ..Default::default() };
        meter.end_usage(&r1).await.unwrap().expect("duration-only report must settle");
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 22_500);

        // 2. Token-only thinking turn (omits audio_seconds): must NOT trigger reset or erase 15s watermark.
        let r2 = EventUsage {
            prompt_token_count: Some(1_000_000),
            response_token_count: Some(0),
            total_token_count: Some(1_000_000),
            ..Default::default()
        };
        meter.end_usage(&r2).await.unwrap().expect("token-only report must settle");
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 22_500 + 1_500_000);

        // 3. 30s duration-only heartbeat with explicit zero optional token fields:
        //    must NOT trigger a false session reset or double-bill prior duration/tokens.
        let r3 = EventUsage {
            cached_content_token_count: Some(0),
            prompt_tokens_details: Some(vec![crate::events::ModalityTokenCount {
                modality: Some("TEXT".into()),
                token_count: Some(0),
            }]),
            audio_seconds: Some(30),
            ..Default::default()
        };
        meter.end_usage(&r3).await.unwrap().expect("second duration-only heartbeat must settle");
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 45_000 + 1_500_000);

        // 4. Final combined report (45s audio, 1M input + 200k output): +15s (22_500) + 200k output (1_500_000).
        let r4 = EventUsage {
            prompt_token_count: Some(1_000_000),
            response_token_count: Some(200_000),
            total_token_count: Some(1_200_000),
            audio_seconds: Some(45),
            ..Default::default()
        };
        meter.end_usage(&r4).await.unwrap().expect("final combined report must settle");
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 67_500 + 3_000_000);

        // 5. New session baseline reset (duration drops 45 -> 10, tokens 0): bills fresh 10s (15_000).
        let r5 = EventUsage { audio_seconds: Some(10), ..Default::default() };
        meter.end_usage(&r5).await.unwrap().expect("session reset report must settle");
        assert_eq!(
            ledger.spent(&key, SpendPeriod::Day).await.unwrap(),
            67_500 + 3_000_000 + 15_000
        );
    }

    #[tokio::test]
    async fn reset_to_zero_without_delta_advances_watermark() {
        let r30 = RealtimeUsage { audio_seconds: Some(30), ..Default::default() };
        let r0 = RealtimeUsage { audio_seconds: Some(0), ..Default::default() };
        let r35 = RealtimeUsage { audio_seconds: Some(35), ..Default::default() };
        assert_eq!(
            r0.step_cumulative(Some(r30)),
            CumulativeStep::ResetEmpty { next_watermark: r0 }
        );
        assert_eq!(r30.step_cumulative(Some(r30)), CumulativeStep::NoChange);
        assert_eq!(
            r35.step_cumulative(Some(r0)),
            CumulativeStep::Billable { delta: r35, next_watermark: r35 }
        );

        // Pure `apply_cumulative` path: [30s] -> [0s] -> [35s] must bill 65s, not 35s.
        let mut watermark = None;
        let d1 = RealtimeUsage::apply_cumulative(
            &mut watermark,
            RealtimeUsage { audio_seconds: Some(30), ..Default::default() },
        );
        let d2 = RealtimeUsage::apply_cumulative(
            &mut watermark,
            RealtimeUsage { audio_seconds: Some(0), ..Default::default() },
        );
        let d3 = RealtimeUsage::apply_cumulative(
            &mut watermark,
            RealtimeUsage { audio_seconds: Some(35), ..Default::default() },
        );
        assert_eq!(d1.and_then(|u| u.audio_seconds), Some(30));
        assert_eq!(d2, None);
        assert_eq!(d3.and_then(|u| u.audio_seconds), Some(35));

        // Duplicate and omitted-counter reports must NOT reset the watermark.
        let dup = RealtimeUsage::apply_cumulative(
            &mut watermark,
            RealtimeUsage { audio_seconds: Some(35), ..Default::default() },
        );
        let omitted = RealtimeUsage::apply_cumulative(&mut watermark, RealtimeUsage::default());
        let next = RealtimeUsage::apply_cumulative(
            &mut watermark,
            RealtimeUsage { audio_seconds: Some(40), ..Default::default() },
        );
        assert_eq!(dup, None);
        assert_eq!(omitted, None);
        assert_eq!(next.and_then(|u| u.audio_seconds), Some(5));

        // `ResponseMeter::end_usage` ledger path: [30s] -> [0s] -> [35s] = 65s (97_500 micro-USD).
        let ledger = Arc::new(InMemorySpendLedger::new(SpendLimits::new()));
        let config = RunConfig::builder().spend_ledger(ledger.clone()).build();
        let meter = ResponseMeter::for_run(
            &config,
            "voice",
            "duplex-agent",
            "gemini-live-duplex-1",
            Some(RealtimePricing::GEMINI_LIVE_DUPLEX_1),
        )
        .unwrap();
        let key = SpendKey::org("voice").with_vendor("gemini");

        assert!(
            meter
                .end_usage(&EventUsage { audio_seconds: Some(30), ..Default::default() })
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            meter
                .end_usage(&EventUsage { audio_seconds: Some(0), ..Default::default() })
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            meter
                .end_usage(&EventUsage { audio_seconds: Some(35), ..Default::default() })
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 65 * 1_500);
    }

    mod proptests {
        use super::*;
        use proptest::prelude::*;

        #[derive(Debug, Clone, Copy)]
        enum ObservationMask {
            DurationOnly,
            DurationOnlyWithExplicitZeroOptionals,
            TokensOnly,
            Combined,
            AudioOnlyNoVideo,
            VideoOnlyNoAudio,
        }

        fn arb_mask() -> impl Strategy<Value = ObservationMask> {
            prop_oneof![
                Just(ObservationMask::DurationOnly),
                Just(ObservationMask::DurationOnlyWithExplicitZeroOptionals),
                Just(ObservationMask::TokensOnly),
                Just(ObservationMask::Combined),
                Just(ObservationMask::AudioOnlyNoVideo),
                Just(ObservationMask::VideoOnlyNoAudio),
            ]
        }

        proptest! {
            #[test]
            fn partial_interleaved_cumulative_reports_satisfy_telescoping_conservation(
                steps in prop::collection::vec((0u32..500, 0u32..500, 0u32..60, 0u32..60, arb_mask()), 1..40)
            ) {
                let mut true_in = 0u32;
                let mut true_out = 0u32;
                let mut true_audio = 0u32;
                let mut true_av = 0u32;

                let mut max_obs_in = 0u32;
                let mut max_obs_out = 0u32;
                let mut max_obs_total = 0u32;
                let mut max_obs_audio = 0u32;
                let mut max_obs_av = 0u32;

                let mut sum_in = 0u32;
                let mut sum_out = 0u32;
                let mut sum_total = 0u32;
                let mut sum_audio = 0u32;
                let mut sum_av = 0u32;

                let mut watermark: Option<RealtimeUsage> = None;

                for (d_in, d_out, d_audio, d_av, mask) in steps {
                    true_in += d_in;
                    true_out += d_out;
                    true_audio += d_audio;
                    true_av += d_av;
                    let true_total = true_in + true_out;

                    let (emit_tokens, explicit_zero_opt_tokens, emit_audio, emit_av) = match mask {
                        ObservationMask::DurationOnly => (false, false, true, true),
                        ObservationMask::DurationOnlyWithExplicitZeroOptionals => {
                            (false, true, true, true)
                        }
                        ObservationMask::TokensOnly => (true, false, false, false),
                        ObservationMask::Combined => (true, false, true, true),
                        ObservationMask::AudioOnlyNoVideo => (false, false, true, false),
                        ObservationMask::VideoOnlyNoAudio => (false, false, false, true),
                    };

                    let report = RealtimeUsage {
                        input_tokens: if emit_tokens { true_in } else { 0 },
                        output_tokens: if emit_tokens { true_out } else { 0 },
                        total_tokens: if emit_tokens { true_total } else { 0 },
                        input_text_tokens: explicit_zero_opt_tokens.then_some(0),
                        cached_input_tokens: explicit_zero_opt_tokens.then_some(0),
                        audio_seconds: emit_audio.then_some(true_audio),
                        audio_video_seconds: emit_av.then_some(true_av),
                        ..Default::default()
                    };

                    if emit_tokens {
                        max_obs_in = max_obs_in.max(true_in);
                        max_obs_out = max_obs_out.max(true_out);
                        max_obs_total = max_obs_total.max(true_total);
                    }
                    if emit_audio {
                        max_obs_audio = max_obs_audio.max(true_audio);
                    }
                    if emit_av {
                        max_obs_av = max_obs_av.max(true_av);
                    }

                    if let Some(prev) = watermark {
                        prop_assert!(
                            !report.regressed_from(&prev),
                            "monotone partial report falsely triggered regression: prev={prev:?}, report={report:?}"
                        );
                    }

                    if let Some(delta) = RealtimeUsage::apply_cumulative(&mut watermark, report) {
                        sum_in += delta.input_tokens;
                        sum_out += delta.output_tokens;
                        sum_total += delta.total_tokens;
                        sum_audio += delta.audio_seconds.unwrap_or(0);
                        sum_av += delta.audio_video_seconds.unwrap_or(0);
                    }
                }

                prop_assert_eq!(sum_in, max_obs_in);
                prop_assert_eq!(sum_out, max_obs_out);
                prop_assert_eq!(sum_total, max_obs_total);
                prop_assert_eq!(sum_audio, max_obs_audio);
                prop_assert_eq!(sum_av, max_obs_av);
            }

            #[test]
            fn baseline_reset_telescopes_independently_across_two_epochs(
                epoch1_in in 10u32..5_000,
                epoch1_out in 10u32..5_000,
                epoch1_audio in 10u32..600,
                epoch2_in in 1u32..9,
                epoch2_out in 1u32..9,
                epoch2_audio in 1u32..9,
                epoch2_extra_in in 1u32..500,
                epoch2_extra_audio in 1u32..120,
            ) {
                let r1 = RealtimeUsage {
                    input_tokens: epoch1_in,
                    output_tokens: epoch1_out,
                    total_tokens: epoch1_in + epoch1_out,
                    audio_seconds: Some(epoch1_audio),
                    ..Default::default()
                };
                // Epoch 2 starts lower on both counters (regression reset).
                let r2 = RealtimeUsage {
                    input_tokens: epoch2_in,
                    output_tokens: epoch2_out,
                    total_tokens: epoch2_in + epoch2_out,
                    audio_seconds: Some(epoch2_audio),
                    ..Default::default()
                };
                // Epoch 2 continues with partial duration-only, then combined.
                let r3 = RealtimeUsage {
                    audio_seconds: Some(epoch2_audio + epoch2_extra_audio),
                    ..Default::default()
                };
                let r4 = RealtimeUsage {
                    input_tokens: epoch2_in + epoch2_extra_in,
                    output_tokens: epoch2_out,
                    total_tokens: epoch2_in + epoch2_extra_in + epoch2_out,
                    audio_seconds: Some(epoch2_audio + epoch2_extra_audio),
                    ..Default::default()
                };

                let mut watermark = None;
                let mut sum_total = 0u32;
                let mut sum_audio = 0u32;
                for r in [r1, r2, r3, r4] {
                    if let Some(delta) = RealtimeUsage::apply_cumulative(&mut watermark, r) {
                        sum_total += delta.total_tokens;
                        sum_audio += delta.audio_seconds.unwrap_or(0);
                    }
                }

                prop_assert_eq!(sum_total, r1.total_tokens + r4.total_tokens);
                prop_assert_eq!(sum_audio, epoch1_audio + epoch2_audio + epoch2_extra_audio);
            }
        }
    }
}
