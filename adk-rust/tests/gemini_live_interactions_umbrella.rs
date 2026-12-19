//! Verifies `adk-rust` umbrella forwarding for `gemini-live-interactions` and
//! `realtime + gemini-interactions`.

#[cfg(any(
    feature = "gemini-live-interactions",
    all(feature = "realtime", feature = "gemini-interactions")
))]
#[test]
fn umbrella_reexports_live_interactions_transport() {
    use adk_rust::realtime::RealtimeModel;
    use adk_rust::realtime::gemini::{
        GEMINI_INTERACTIONS_DEFAULT_MODEL, GeminiInteractionsBackend, GeminiInteractionsModel,
        GeminiInteractionsSession,
    };

    let _session_ty_anchor: Option<std::marker::PhantomData<GeminiInteractionsSession>> = None;
    let model = GeminiInteractionsModel::with_default_model(GeminiInteractionsBackend::studio("k"));
    assert_eq!(model.model_id(), GEMINI_INTERACTIONS_DEFAULT_MODEL);

    #[cfg(all(feature = "gemini-live-interactions", not(feature = "gemini-live")))]
    {
        // Standalone `gemini-live-interactions` does not pull legacy `gemini-live`.
        const { assert!(!cfg!(feature = "gemini-live")) };
    }
}
