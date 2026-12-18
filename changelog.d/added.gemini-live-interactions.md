- **Gemini Live Interactions transport** (`adk-realtime`, `adk-model`): added the
  standalone `gemini-interactions` feature implementing `GeminiInteractionsBackend`,
  `GeminiInteractionsModel`, and `GeminiInteractionsSession` over
  `POST /v1beta/interactions` and `wss://generativelanguage.googleapis.com/v1beta/interactions/live`
  for `models/gemini-live-1`, isolated from legacy `BidiGenerateContent`. Added
  `RealtimeError::InteractionExpired`, `RealtimeSession::{complete_silently, suspend_detached}`
  (forwarded on `RealtimeRunner`), modality-split cached input fields on `RealtimeUsage`,
  `Usage::cumulative` handling in `ResponseMeter`, and promoted `GEMINI_LIVE_DEFAULT` to
  `"gemini-live-1"`.
