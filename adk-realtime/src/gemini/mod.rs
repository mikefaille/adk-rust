//! Gemini Live API provider.
//!
//! This module provides the Gemini implementation of the realtime traits,
//! connecting to Google's WebSocket-based Live API.
//!
//! # Status
//!
//! This provider is currently a work in progress. The Gemini Live API has
//! some differences from OpenAI's Realtime API:
//!
//! - Input audio: 16kHz mono PCM
//! - Output audio: 24kHz mono PCM
//! - Different VAD settings
//! - Different tool calling format
//!
//! # Example
//!
//! ```rust,ignore
//! use adk_realtime::gemini::{GeminiRealtimeModel, GeminiLiveBackend};
//! use adk_realtime::{RealtimeModel, RealtimeConfig};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let backend = GeminiLiveBackend::Studio {
//!         api_key: std::env::var("GOOGLE_API_KEY")?
//!     };
//!
//!     // Only Gemini 3.8 Live is supported; see `DEFAULT_MODEL`.
//!     let model = GeminiRealtimeModel::new(backend, "models/gemini-3.8-live");
//!
//!     let config = RealtimeConfig::default()
//!         .with_instruction("You are a helpful assistant.");
//!
//!     let session = model.connect(config).await?;
//!
//!     // Use the session...
//!     session.close().await?;
//!     Ok(())
//! }
//! ```

#[cfg(feature = "gemini")]
mod model;
#[cfg(feature = "gemini")]
mod session;

#[cfg(feature = "gemini-interactions")]
pub mod interactions;

#[cfg(feature = "gemini")]
pub use model::GeminiRealtimeModel;
#[cfg(feature = "gemini")]
pub use session::{
    ActivityDetection, ActivitySignalOutcome, ActivitySignaller, GeminiLiveBackend,
    GeminiRealtimeSession,
};

#[cfg(feature = "gemini-interactions")]
pub use interactions::{
    GEMINI_INTERACTIONS_DEFAULT_MODEL, GEMINI_INTERACTIONS_HTTP_BASE, GEMINI_INTERACTIONS_WS_URL,
    GeminiInteractionsBackend, GeminiInteractionsModel, GeminiInteractionsSession,
    InteractionsCredential, InteractionsModelProfile,
};

#[cfg(feature = "vertex-live")]
pub use session::build_vertex_live_url;

/// Ensure the model ID is prefixed with `"models/"` unless it already carries a
/// recognized Google resource prefix.
pub fn normalize_model_id(model_id: &str) -> String {
    if model_id.starts_with("models/")
        || model_id.starts_with("tunedModels/")
        || model_id.starts_with("projects/")
        || model_id.starts_with("publishers/")
    {
        model_id.to_string()
    } else {
        format!("models/{model_id}")
    }
}

/// Gemini Live API WebSocket URL template.
#[cfg(feature = "gemini")]
pub const GEMINI_LIVE_URL: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

/// URL template for Vertex AI Live WebSocket endpoint.
/// Use `build_vertex_live_url()` to construct the full URL with region and project ID.
#[cfg(feature = "vertex-live")]
pub const VERTEX_LIVE_URL_TEMPLATE: &str = "wss://{region}-aiplatform.googleapis.com/ws/google.cloud.aiplatform.v1beta1.LlmBidiService/BidiGenerateContent?project_id={project_id}";

/// Default model for Gemini Live (`BidiGenerateContent`).
#[cfg(feature = "gemini")]
pub const DEFAULT_MODEL: &str = "models/gemini-3.8-live";

/// Available voices for Gemini Live (varies by model).
pub const GEMINI_VOICES: &[&str] = &["Puck", "Charon", "Kore", "Fenrir", "Aoede"];
