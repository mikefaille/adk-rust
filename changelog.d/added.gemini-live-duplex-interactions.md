- **Gemini Live Duplex 1 & ephemeral auth-token capabilities** (`adk-realtime`, `adk-gemini`):
  enclosed Live Interactions model rules in `InteractionsModelProfile` (`Live1`, `LiveDuplex1`,
  `Other`) and credential capabilities in `InteractionsCredential` (`ApiKey`, `EphemeralToken`),
  added `GeminiInteractionsBackend::{studio_ephemeral, create_auth_token, revoke_auth_token}`,
  `GeminiInteractionsSession::complete`, `GeminiInteractionsModel::with_silence_keepalive`,
  non-destructive pre-transport refusals (`RealtimeError::is_pre_transport_refusal`) in
  `RecoverySupervisor::invoke_write_scoped`, full-duplex overlapping user-transcript speech guards
  in `ProtocolCore`, product-poset cumulative watermark joins for dual duration + token metering
  (`Usage`/`RealtimeUsage::{audio_seconds, audio_video_seconds}`,
  `RealtimePricing::{GEMINI_LIVE_1, GEMINI_LIVE_DUPLEX_1}`), and
  `GeminiPricing::GEMINI_LIVE_DUPLEX_1`.
