use super::*;
use crate::audio::AudioChunk;
use crate::events::{ClientEvent, ServerEvent, ToolResponse};
use crate::recovery::{RealtimeRecovery, RecoveredSession, RecoveryContinuity};
use async_trait::async_trait;
use proptest::prelude::*;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

#[derive(Clone, Copy)]
enum DetachBehavior {
    Unsupported,
    DetachOk,
    Hang,
    FailExpired,
}

type OnSendToolResponse = Arc<dyn Fn(ToolResponse) -> Result<()> + Send + Sync>;

/// Unified configurable test double replacing repeated 15-method mock
/// `RealtimeSession` boilerplate across supervisor unit and concurrency suites.
struct StubSession {
    id: String,
    recovery: Option<Arc<dyn RealtimeRecovery>>,
    detach_behavior: DetachBehavior,
    complete_ok: bool,
    complete_expired: bool,
    complete_gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    on_send_tool_response: Option<OnSendToolResponse>,
    on_send_tool_output: Option<OnSendToolResponse>,
    delayed_output: Option<(&'static str, Duration)>,
    create_response_calls: Option<Arc<AtomicUsize>>,
    send_tool_response_entered: Option<Arc<tokio::sync::Notify>>,
    suppress_tool_delivery: bool,
    queued_events: parking_lot::Mutex<std::collections::VecDeque<ServerEvent>>,
    on_next_event: Option<Arc<dyn Fn() + Send + Sync>>,
    gracefully_ended: AtomicBool,
    closed: AtomicBool,
    detached: AtomicBool,
}

impl StubSession {
    fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            recovery: None,
            detach_behavior: DetachBehavior::Unsupported,
            complete_ok: false,
            complete_expired: false,
            complete_gate: None,
            on_send_tool_response: None,
            on_send_tool_output: None,
            delayed_output: None,
            create_response_calls: None,
            send_tool_response_entered: None,
            suppress_tool_delivery: false,
            queued_events: parking_lot::Mutex::new(std::collections::VecDeque::new()),
            on_next_event: None,
            gracefully_ended: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            detached: AtomicBool::new(false),
        }
    }

    fn with_blocking_send_tool_response(mut self, entered: Arc<tokio::sync::Notify>) -> Self {
        self.send_tool_response_entered = Some(entered);
        self
    }

    fn with_on_send_tool_response(
        mut self,
        handler: impl Fn(ToolResponse) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.on_send_tool_response = Some(Arc::new(handler));
        self
    }

    fn with_on_send_tool_output(
        mut self,
        handler: impl Fn(ToolResponse) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.on_send_tool_output = Some(Arc::new(handler));
        self
    }

    fn with_delayed_output(mut self, call_id: &'static str, delay: Duration) -> Self {
        self.delayed_output = Some((call_id, delay));
        self
    }

    fn with_suppressed_tool_delivery(mut self) -> Self {
        self.suppress_tool_delivery = true;
        self
    }

    fn with_create_response_counter(mut self, counter: Arc<AtomicUsize>) -> Self {
        self.create_response_calls = Some(counter);
        self
    }

    fn with_queued_events(mut self, events: impl IntoIterator<Item = ServerEvent>) -> Self {
        self.queued_events = parking_lot::Mutex::new(events.into_iter().collect());
        self
    }

    #[cfg(feature = "integration")]
    fn with_on_next_event(mut self, handler: impl Fn() + Send + Sync + 'static) -> Self {
        self.on_next_event = Some(Arc::new(handler));
        self
    }

    fn with_recovery(mut self, recovery: Arc<dyn RealtimeRecovery>) -> Self {
        self.recovery = Some(recovery);
        self
    }

    fn with_detach_behavior(mut self, detach_behavior: DetachBehavior) -> Self {
        self.detach_behavior = detach_behavior;
        self
    }

    fn with_complete_ok(mut self) -> Self {
        self.complete_ok = true;
        self
    }

    fn with_complete_expired(mut self) -> Self {
        self.complete_expired = true;
        self
    }

    fn with_complete_gate(
        mut self,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) -> Self {
        self.complete_gate = Some((entered, release));
        self
    }

    fn was_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn was_detached(&self) -> bool {
        self.detached.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl RealtimeSession for StubSession {
    fn session_id(&self) -> &str {
        &self.id
    }

    fn is_connected(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
    }

    fn is_gracefully_ended(&self) -> bool {
        self.gracefully_ended.load(Ordering::Acquire)
    }

    fn recovery(&self) -> Option<&dyn RealtimeRecovery> {
        self.recovery.as_ref().map(|r| r.as_ref())
    }

    async fn send_audio(&self, _audio: &AudioChunk) -> Result<()> {
        Ok(())
    }

    async fn send_audio_base64(&self, _audio_base64: &str) -> Result<()> {
        Ok(())
    }

    async fn send_text(&self, _text: &str) -> Result<()> {
        Ok(())
    }

    async fn send_tool_response(&self, response: ToolResponse) -> Result<()> {
        self.send_tool_response_checked(response).await.map(|_| ())
    }

    async fn send_tool_output(&self, response: ToolResponse) -> Result<()> {
        self.send_tool_output_checked(response).await.map(|_| ())
    }

    async fn send_tool_response_checked(
        &self,
        response: ToolResponse,
    ) -> Result<crate::session::ToolDelivery> {
        if let Some(entered) = &self.send_tool_response_entered {
            entered.notify_one();
            futures::future::pending::<()>().await;
        }
        if self.suppress_tool_delivery {
            return Ok(crate::session::ToolDelivery::Suppressed);
        }
        match &self.on_send_tool_response {
            Some(handler) => handler(response).map(|()| crate::session::ToolDelivery::Sent),
            None => Ok(crate::session::ToolDelivery::Sent),
        }
    }

    async fn send_tool_output_checked(
        &self,
        response: ToolResponse,
    ) -> Result<crate::session::ToolDelivery> {
        if let Some((target_id, delay)) = self.delayed_output
            && response.call_id == target_id
        {
            tokio::time::sleep(delay).await;
        }
        if self.suppress_tool_delivery {
            return Ok(crate::session::ToolDelivery::Suppressed);
        }
        match &self.on_send_tool_output {
            Some(handler) => handler(response).map(|()| crate::session::ToolDelivery::Sent),
            None => self.send_tool_response_checked(response).await,
        }
    }

    async fn commit_audio(&self) -> Result<()> {
        Ok(())
    }

    async fn clear_audio(&self) -> Result<()> {
        Ok(())
    }

    async fn create_response(&self) -> Result<()> {
        if let Some(counter) = &self.create_response_calls {
            counter.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    async fn interrupt(&self) -> Result<()> {
        Ok(())
    }

    async fn send_event(&self, _event: ClientEvent) -> Result<()> {
        Ok(())
    }

    async fn next_event(&self) -> Option<Result<ServerEvent>> {
        let ev = self.queued_events.lock().pop_front()?;
        if let Some(cb) = &self.on_next_event {
            cb();
        }
        Some(Ok(ev))
    }

    fn events(
        &self,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = Result<ServerEvent>> + Send + '_>> {
        Box::pin(futures::stream::empty())
    }

    async fn complete_silently(&self) -> Result<bool> {
        if let Some((entered, release)) = &self.complete_gate {
            entered.notify_one();
            release.notified().await;
        }
        if self.complete_expired {
            Err(RealtimeError::InteractionExpired)
        } else {
            Ok(self.complete_ok)
        }
    }

    async fn suspend_detached(&self) -> Result<bool> {
        match self.detach_behavior {
            DetachBehavior::Unsupported => Ok(false),
            DetachBehavior::DetachOk => {
                self.detached.store(true, Ordering::SeqCst);
                Ok(true)
            }
            DetachBehavior::Hang => futures::future::pending().await,
            DetachBehavior::FailExpired => Err(RealtimeError::InteractionExpired),
        }
    }

    async fn close(&self) -> Result<()> {
        self.closed.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn mutate_context(
        &self,
        _config: crate::config::RealtimeConfig,
    ) -> Result<crate::session::ContextMutationOutcome> {
        Ok(crate::session::ContextMutationOutcome::Applied)
    }
}

struct StubModel;

#[async_trait]
impl crate::model::RealtimeModel for StubModel {
    fn provider(&self) -> &str {
        "stub"
    }
    fn model_id(&self) -> &str {
        "stub-model"
    }
    fn supports_realtime(&self) -> bool {
        true
    }
    fn supported_input_formats(&self) -> Vec<crate::audio::AudioFormat> {
        vec![]
    }
    fn supported_output_formats(&self) -> Vec<crate::audio::AudioFormat> {
        vec![]
    }
    fn available_voices(&self) -> Vec<&'static str> {
        vec![]
    }
    async fn connect(
        &self,
        _config: crate::config::RealtimeConfig,
    ) -> Result<crate::session::BoxedSession> {
        Ok(Box::new(StubSession::new("stub-connected")))
    }
}

#[test]
fn not_quiescent_error_category() {
    assert_eq!(error_category(&RealtimeError::NotQuiescent), "not-quiescent");
    assert_eq!(error_category(&RealtimeError::InteractionExpired), "interaction-expired");
}

struct CoalescingRecovery {
    recover_count: Arc<AtomicUsize>,
    active_recoveries: Arc<AtomicUsize>,
    max_active_recoveries: Arc<AtomicUsize>,
}

#[async_trait]
impl RealtimeRecovery for CoalescingRecovery {
    fn classify(&self, _cause: &RecoveryCause) -> RecoveryDisposition {
        RecoveryDisposition::Recoverable
    }

    async fn recover(&self, _context: RecoveryContext<'_>) -> Result<RecoveredSession> {
        self.recover_count.fetch_add(1, Ordering::SeqCst);
        let active = self.active_recoveries.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active_recoveries.fetch_max(active, Ordering::SeqCst);

        tokio::time::sleep(Duration::from_millis(50)).await;

        self.active_recoveries.fetch_sub(1, Ordering::SeqCst);
        let session = Arc::new(StubSession::new("gen-1-recovered"));
        Ok(RecoveredSession::new(session, RecoveryContinuity::Resumed))
    }
}

#[tokio::test]
async fn test_concurrent_coalescing() {
    let recover_count = Arc::new(AtomicUsize::new(0));
    let active_recoveries = Arc::new(AtomicUsize::new(0));
    let max_active_recoveries = Arc::new(AtomicUsize::new(0));

    let mock_rec = Arc::new(CoalescingRecovery {
        recover_count: Arc::clone(&recover_count),
        active_recoveries,
        max_active_recoveries: Arc::clone(&max_active_recoveries),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(3).unwrap())
        .with_deadline(Duration::from_secs(5));

    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor = RecoverySupervisor::with_initial_session(policy, config, initial_session);

    let mut join_handles = Vec::new();
    let sup_arc = Arc::new(supervisor);
    for _ in 0..3 {
        let sup_clone = Arc::clone(&sup_arc);
        let handle = tokio::spawn(async move {
            let report = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
            sup_clone.report_failure(report).await
        });
        join_handles.push(handle);
    }

    let mut results = Vec::new();
    for handle in join_handles {
        results.push(handle.await.unwrap());
    }

    assert_eq!(recover_count.load(Ordering::SeqCst), 1);
    assert_eq!(max_active_recoveries.load(Ordering::SeqCst), 1);

    let mut success_count = 0;
    for res in results {
        match res.unwrap() {
            RecoveryOutcome::Recovered { session, continuity } => {
                success_count += 1;
                assert_eq!(session.session_id(), "gen-1-recovered");
                assert_eq!(continuity, RecoveryContinuity::Resumed);
            }
            RecoveryOutcome::Stale(session) => {
                success_count += 1;
                assert_eq!(session.session_id(), "gen-1-recovered");
            }
            RecoveryOutcome::Exhausted => {
                panic!("Expected Recovered or Stale, got Exhausted");
            }
        }
    }
    assert_eq!(success_count, 3);
}

#[tokio::test]
async fn test_delayed_report_after_publication() {
    let recover_count = Arc::new(AtomicUsize::new(0));
    let active_recoveries = Arc::new(AtomicUsize::new(0));
    let max_active_recoveries = Arc::new(AtomicUsize::new(0));

    let mock_rec = Arc::new(CoalescingRecovery {
        recover_count: Arc::clone(&recover_count),
        active_recoveries,
        max_active_recoveries,
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(3).unwrap())
        .with_deadline(Duration::from_secs(5));

    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor = RecoverySupervisor::with_initial_session(policy, config, initial_session);

    let report0 = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
    let res0 = supervisor.report_failure(report0).await.unwrap();
    match res0 {
        RecoveryOutcome::Recovered { session, .. } => {
            assert_eq!(session.session_id(), "gen-1-recovered");
        }
        _ => panic!("Expected Recovered"),
    }

    assert_eq!(recover_count.load(Ordering::SeqCst), 1);

    let report_stale = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
    let res_stale = supervisor.report_failure(report_stale).await.unwrap();
    match res_stale {
        RecoveryOutcome::Stale(session) => {
            assert_eq!(session.session_id(), "gen-1-recovered");
        }
        _ => panic!("Expected Stale"),
    }
}

struct BarrierRecovery {
    entered_notify: Arc<tokio::sync::Notify>,
    unblock_notify: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl RealtimeRecovery for BarrierRecovery {
    fn classify(&self, _cause: &RecoveryCause) -> RecoveryDisposition {
        RecoveryDisposition::Recoverable
    }

    async fn recover(&self, _context: RecoveryContext<'_>) -> Result<RecoveredSession> {
        self.entered_notify.notify_one();
        self.unblock_notify.notified().await;
        let session = Arc::new(StubSession::new("gen-1-recovered"));
        Ok(RecoveredSession::new(session, RecoveryContinuity::Reconnected))
    }
}

#[tokio::test]
async fn test_monotonic_failure_prevents_write_resurrection() {
    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let unblock_notify = Arc::new(tokio::sync::Notify::new());

    let mock_rec = Arc::new(BarrierRecovery {
        entered_notify: Arc::clone(&entered_notify),
        unblock_notify: Arc::clone(&unblock_notify),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(3).unwrap())
        .with_deadline(Duration::from_secs(5));

    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    assert!(supervisor.admit_write().await.is_ok());

    let sup_clone = Arc::clone(&supervisor);
    let reporter_handle = tokio::spawn(async move {
        let report = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
        sup_clone.report_failure(report).await
    });

    entered_notify.notified().await;

    assert!(supervisor.admit_write().await.is_err(), "Dead generation 0 must be non-writable");

    reporter_handle.abort();
    let _ = reporter_handle.await;

    assert!(supervisor.admit_write().await.is_err());

    unblock_notify.notify_one();
}

#[tokio::test]
async fn test_caller_drop_does_not_strand_recovery() {
    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let unblock_notify = Arc::new(tokio::sync::Notify::new());

    let mock_rec = Arc::new(BarrierRecovery {
        entered_notify: Arc::clone(&entered_notify),
        unblock_notify: Arc::clone(&unblock_notify),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(3).unwrap())
        .with_deadline(Duration::from_secs(5));

    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let mut gen_rx = supervisor.subscribe_generation();

    let sup_clone = Arc::clone(&supervisor);
    let reporter_handle = tokio::spawn(async move {
        let report = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
        sup_clone.report_failure(report).await
    });

    entered_notify.notified().await;

    reporter_handle.abort();
    let _ = reporter_handle.await;

    unblock_notify.notify_one();

    let timeout_res = tokio::time::timeout(Duration::from_secs(2), gen_rx.changed()).await;
    assert!(timeout_res.is_ok(), "supervisor background recovery must not strand");
    assert_eq!(*gen_rx.borrow(), 1);
    assert_eq!(supervisor.status().await, TransportStatus::Healthy);
}

#[tokio::test]
async fn test_authority_snapshot_during_recovery() {
    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let unblock_notify = Arc::new(tokio::sync::Notify::new());

    let mock_rec = Arc::new(BarrierRecovery {
        entered_notify: Arc::clone(&entered_notify),
        unblock_notify: Arc::clone(&unblock_notify),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(3).unwrap())
        .with_deadline(Duration::from_secs(5));

    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let sup_clone = Arc::clone(&supervisor);
    let _reporter_handle = tokio::spawn(async move {
        let report = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
        sup_clone.report_failure(report).await
    });

    entered_notify.notified().await;

    let auth_gen = supervisor.get_active_generation().await.unwrap();
    assert_eq!(auth_gen.id, 0);
    assert_eq!(auth_gen.session.session_id(), "gen-0");
    assert!(supervisor.admit_write().await.is_err());

    unblock_notify.notify_one();
}

struct MultiAttemptRecovery {
    attempts: Arc<AtomicUsize>,
    fail_first_k: usize,
    entered_notify: Arc<tokio::sync::Notify>,
    unblock_attempt_1: Option<Arc<tokio::sync::Notify>>,
}

#[async_trait]
impl RealtimeRecovery for MultiAttemptRecovery {
    fn classify(&self, _cause: &RecoveryCause) -> RecoveryDisposition {
        RecoveryDisposition::Recoverable
    }

    fn classify_attempt_error(&self, _error: &RealtimeError) -> RecoveryDisposition {
        RecoveryDisposition::Recoverable
    }

    async fn recover(&self, _context: RecoveryContext<'_>) -> Result<RecoveredSession> {
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
        self.entered_notify.notify_one();
        if attempt == 1
            && let Some(ref unblock) = self.unblock_attempt_1
        {
            unblock.notified().await;
        }
        if attempt <= self.fail_first_k {
            Err(RealtimeError::provider(format!("simulated failure on attempt {}", attempt)))
        } else {
            let session = Arc::new(StubSession::new("gen-1-recovered"));
            Ok(RecoveredSession::new(session, RecoveryContinuity::Reconnected))
        }
    }
}

#[tokio::test]
async fn test_planned_rotation_promotion_candidate_fails_reactive_retry_succeeds() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let unblock_attempt_1 = Arc::new(tokio::sync::Notify::new());

    let mock_rec = Arc::new(MultiAttemptRecovery {
        attempts: Arc::clone(&attempts),
        fail_first_k: 1,
        entered_notify: Arc::clone(&entered_notify),
        unblock_attempt_1: Some(Arc::clone(&unblock_attempt_1)),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(3).unwrap())
        .with_initial_delay(Duration::from_millis(10))
        .with_deadline(Duration::from_secs(5));

    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let sup_clone = Arc::clone(&supervisor);
    let planned_handle = tokio::spawn(async move {
        sup_clone
            .execute_planned_replacement(
                0,
                RecoveryCause::PlannedRotation { time_left: Some("30s".into()) },
            )
            .await
    });

    entered_notify.notified().await;

    let sup_fail = Arc::clone(&supervisor);
    let fail_handle = tokio::spawn(async move {
        let report = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
        sup_fail.report_failure(report).await
    });

    while supervisor.status().await != TransportStatus::Recovering {
        tokio::task::yield_now().await;
    }

    unblock_attempt_1.notify_one();

    let fail_res = fail_handle.await.unwrap().unwrap();
    match fail_res {
        RecoveryOutcome::Recovered { session, .. } => {
            assert_eq!(session.session_id(), "gen-1-recovered");
        }
        _ => panic!("Expected Recovered after attempt 2"),
    }

    let planned_res = planned_handle.await.unwrap().unwrap();
    match planned_res {
        RecoveryOutcome::Recovered { session, .. } => {
            assert_eq!(session.session_id(), "gen-1-recovered");
        }
        _ => panic!("Expected Recovered"),
    }

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(supervisor.status().await, TransportStatus::Healthy);
}

#[tokio::test]
async fn test_planned_rotation_promotion_all_attempts_fail_exhausts() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let unblock_attempt_1 = Arc::new(tokio::sync::Notify::new());

    let mock_rec = Arc::new(MultiAttemptRecovery {
        attempts: Arc::clone(&attempts),
        fail_first_k: 10,
        entered_notify: Arc::clone(&entered_notify),
        unblock_attempt_1: Some(Arc::clone(&unblock_attempt_1)),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(2).unwrap())
        .with_initial_delay(Duration::from_millis(10))
        .with_deadline(Duration::from_secs(5));

    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let sup_clone = Arc::clone(&supervisor);
    let planned_handle = tokio::spawn(async move {
        sup_clone
            .execute_planned_replacement(
                0,
                RecoveryCause::PlannedRotation { time_left: Some("30s".into()) },
            )
            .await
    });

    entered_notify.notified().await;

    let sup_fail = Arc::clone(&supervisor);
    let fail_handle = tokio::spawn(async move {
        let report = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
        sup_fail.report_failure(report).await
    });

    while supervisor.status().await != TransportStatus::Recovering {
        tokio::task::yield_now().await;
    }

    unblock_attempt_1.notify_one();

    let fail_res = fail_handle.await.unwrap();
    assert!(fail_res.is_err());
    assert_eq!(supervisor.status().await, TransportStatus::Exhausted);
    let _ = planned_handle.await;
}

#[tokio::test]
async fn test_planned_candidate_failure_keeps_healthy_n() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let entered_notify = Arc::new(tokio::sync::Notify::new());

    let mock_rec = Arc::new(MultiAttemptRecovery {
        attempts: Arc::clone(&attempts),
        fail_first_k: 1,
        entered_notify: Arc::clone(&entered_notify),
        unblock_attempt_1: None,
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(3).unwrap())
        .with_deadline(Duration::from_secs(5));

    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let res = supervisor
        .execute_planned_replacement(
            0,
            RecoveryCause::PlannedRotation { time_left: Some("30s".into()) },
        )
        .await;

    assert!(res.is_err(), "Planned candidate failure returns error");
    assert_eq!(supervisor.status().await, TransportStatus::Healthy);
    assert!(supervisor.admit_write().await.is_ok());
}

#[tokio::test]
async fn test_returned_generation_shares_write_gate_identity() {
    let mock_rec = Arc::new(CoalescingRecovery {
        recover_count: Arc::new(AtomicUsize::new(0)),
        active_recoveries: Arc::new(AtomicUsize::new(0)),
        max_active_recoveries: Arc::new(AtomicUsize::new(0)),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default();
    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor = RecoverySupervisor::with_initial_session(policy, config, initial_session);

    let gen_handle = supervisor.admit_write().await.unwrap();
    assert_eq!(gen_handle.phase(), GenerationPhase::Open);
    assert!(gen_handle.is_writable());

    let report = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
    let _ = supervisor.report_failure(report).await;

    assert_eq!(gen_handle.phase(), GenerationPhase::Failed);
    assert!(!gen_handle.is_writable(), "Returned handle must see GenerationPhase::Failed");
}

#[tokio::test]
async fn test_supreme_close_cancels_candidate() {
    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let unblock_notify = Arc::new(tokio::sync::Notify::new());

    let mock_rec = Arc::new(BarrierRecovery {
        entered_notify: Arc::clone(&entered_notify),
        unblock_notify: Arc::clone(&unblock_notify),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(3).unwrap())
        .with_deadline(Duration::from_secs(5));

    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor = RecoverySupervisor::with_initial_session(policy, config, initial_session);

    let sup_arc = Arc::new(supervisor);
    let sup_clone = Arc::clone(&sup_arc);
    let planned_handle = tokio::spawn(async move {
        sup_clone
            .execute_planned_replacement(
                0,
                RecoveryCause::PlannedRotation { time_left: Some("30s".into()) },
            )
            .await
    });

    entered_notify.notified().await;

    sup_arc.close().await.unwrap();

    assert_eq!(sup_arc.status().await, TransportStatus::Closed);
    assert!(!sup_arc.is_connected().await);

    unblock_notify.notify_one();
    let _ = planned_handle.await;
}

#[tokio::test]
async fn test_planned_rotation_deadline_safety_margins() {
    let test_cases = [
        ("500ms", Duration::from_millis(100)),
        ("1s", Duration::from_millis(100)),
        ("2s", Duration::from_millis(100)),
        ("5s", Duration::from_secs(3)),
        ("30s", Duration::from_secs(5)),
    ];

    for (dur_str, expected_min_dur) in test_cases {
        let parsed = parse_duration_string(dur_str).unwrap();
        let safety_margin = Duration::from_secs(2);
        let min_window = Duration::from_millis(100);
        let capped_dur =
            if parsed > safety_margin { parsed - safety_margin } else { parsed.min(min_window) };
        assert!(capped_dur >= expected_min_dur);
    }
}

#[tokio::test]
async fn test_config_revision_change_rejects_stale_candidate() {
    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let unblock_notify = Arc::new(tokio::sync::Notify::new());

    let mock_rec = Arc::new(BarrierRecovery {
        entered_notify: Arc::clone(&entered_notify),
        unblock_notify: Arc::clone(&unblock_notify),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default().with_deadline(Duration::from_secs(5));
    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let sup_clone = Arc::clone(&supervisor);
    let planned_handle = tokio::spawn(async move {
        sup_clone
            .execute_planned_replacement(
                0,
                RecoveryCause::PlannedRotation { time_left: Some("30s".into()) },
            )
            .await
    });

    entered_notify.notified().await;
    supervisor.update_config(|cfg| cfg.voice = Some("updated_voice".into())).await;
    unblock_notify.notify_one();

    let planned_res = planned_handle.await.unwrap();
    assert!(planned_res.is_err(), "Stale candidate publication must be rejected");
    assert_eq!(supervisor.status().await, TransportStatus::Healthy);
    assert!(supervisor.admit_write().await.is_ok());

    let sup_fail = Arc::clone(&supervisor);
    let report = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
    let fail_handle = tokio::spawn(async move { sup_fail.report_failure(report).await });

    entered_notify.notified().await;
    unblock_notify.notify_one();

    let fail_res = fail_handle.await.unwrap().unwrap();
    match fail_res {
        RecoveryOutcome::Recovered { session, .. } => {
            assert_eq!(session.session_id(), "gen-1-recovered");
        }
        _ => panic!("Expected Recovered session on real failure after stale planned candidate"),
    }
}

#[tokio::test]
async fn test_reactive_stale_config_retries_and_succeeds() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let unblock_notify = Arc::new(tokio::sync::Notify::new());

    struct RevisionAwareRecovery {
        attempts: Arc<AtomicUsize>,
        entered_notify: Arc<tokio::sync::Notify>,
        unblock_notify: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl RealtimeRecovery for RevisionAwareRecovery {
        fn classify(&self, _cause: &RecoveryCause) -> RecoveryDisposition {
            RecoveryDisposition::Recoverable
        }

        fn classify_attempt_error(&self, _error: &RealtimeError) -> RecoveryDisposition {
            RecoveryDisposition::Recoverable
        }

        async fn recover(&self, context: RecoveryContext<'_>) -> Result<RecoveredSession> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
            self.entered_notify.notify_one();
            if attempt == 1 {
                self.unblock_notify.notified().await;
            }
            let session = Arc::new(StubSession::new(format!(
                "gen-1-recovered-rev-{}",
                context.config.voice.as_deref().unwrap_or("default")
            )));
            Ok(RecoveredSession::new(session, RecoveryContinuity::Reconnected))
        }
    }

    let mock_rec = Arc::new(RevisionAwareRecovery {
        attempts: Arc::clone(&attempts),
        entered_notify: Arc::clone(&entered_notify),
        unblock_notify: Arc::clone(&unblock_notify),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(3).unwrap())
        .with_initial_delay(Duration::from_millis(10))
        .with_deadline(Duration::from_secs(5));

    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let sup_clone = Arc::clone(&supervisor);
    let fail_handle = tokio::spawn(async move {
        let report = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
        sup_clone.report_failure(report).await
    });

    entered_notify.notified().await;
    supervisor.update_config(|cfg| cfg.voice = Some("rev2_voice".into())).await;
    unblock_notify.notify_one();

    let fail_res = fail_handle.await.unwrap().unwrap();
    match fail_res {
        RecoveryOutcome::Recovered { session, .. } => {
            assert_eq!(session.session_id(), "gen-1-recovered-rev-rev2_voice");
        }
        _ => panic!("Expected Recovered session after retry with new config"),
    }

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn test_planned_to_reactive_promotion_fatal_cause_aborts() {
    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let unblock_notify = Arc::new(tokio::sync::Notify::new());

    struct FatalCauseRecovery {
        entered_notify: Arc<tokio::sync::Notify>,
        unblock_notify: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl RealtimeRecovery for FatalCauseRecovery {
        fn classify(&self, cause: &RecoveryCause) -> RecoveryDisposition {
            match cause {
                RecoveryCause::PlannedRotation { .. } => RecoveryDisposition::Recoverable,
                RecoveryCause::ReadFailed(_) => RecoveryDisposition::Fatal,
                _ => RecoveryDisposition::Recoverable,
            }
        }

        fn classify_attempt_error(&self, _error: &RealtimeError) -> RecoveryDisposition {
            RecoveryDisposition::Recoverable
        }

        async fn recover(&self, _context: RecoveryContext<'_>) -> Result<RecoveredSession> {
            self.entered_notify.notify_one();
            self.unblock_notify.notified().await;
            Err(RealtimeError::provider("simulated connection failure"))
        }
    }

    let mock_rec = Arc::new(FatalCauseRecovery {
        entered_notify: Arc::clone(&entered_notify),
        unblock_notify: Arc::clone(&unblock_notify),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(3).unwrap())
        .with_initial_delay(Duration::from_millis(10))
        .with_deadline(Duration::from_secs(5));

    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let sup_clone = Arc::clone(&supervisor);
    let planned_handle = tokio::spawn(async move {
        sup_clone
            .execute_planned_replacement(
                0,
                RecoveryCause::PlannedRotation { time_left: Some("30s".into()) },
            )
            .await
    });

    entered_notify.notified().await;

    let sup_fail = Arc::clone(&supervisor);
    let fail_handle = tokio::spawn(async move {
        let report = FailureReport {
            generation: 0,
            cause: RecoveryCause::ReadFailed(Arc::new(RealtimeError::provider(
                "unrecoverable auth error",
            ))),
        };
        sup_fail.report_failure(report).await
    });

    while supervisor.status().await != TransportStatus::Recovering {
        tokio::task::yield_now().await;
    }

    unblock_notify.notify_one();

    let fail_res = fail_handle.await.unwrap();
    assert!(fail_res.is_err());
    assert_eq!(supervisor.status().await, TransportStatus::Exhausted);
    let _ = planned_handle.await;
}

#[tokio::test]
async fn test_backoff_respects_max_delay() {
    let policy = RecoveryPolicy::default()
        .with_initial_delay(Duration::from_millis(100))
        .with_max_delay(Duration::from_millis(200));

    let base_delay = policy.initial_delay();
    for attempt in 1..=5 {
        let factor = 2u32.checked_pow(attempt - 1).unwrap_or(u32::MAX);
        let backoff = base_delay.saturating_mul(factor).min(policy.max_delay());
        assert!(backoff <= Duration::from_millis(200), "Backoff must not exceed max_delay");
    }
}

#[tokio::test]
async fn test_fresh_deadline_takeover_on_promoted_in_flight_attempt() {
    tokio::time::pause();

    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let unblock_notify = Arc::new(tokio::sync::Notify::new());

    let mock_rec = Arc::new(BarrierRecovery {
        entered_notify: Arc::clone(&entered_notify),
        unblock_notify: Arc::clone(&unblock_notify),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(3).unwrap())
        .with_deadline(Duration::from_secs(5));

    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let sup_planned = Arc::clone(&supervisor);
    let planned_handle = tokio::spawn(async move {
        sup_planned
            .execute_planned_replacement(
                0,
                RecoveryCause::PlannedRotation { time_left: Some("2100ms".into()) },
            )
            .await
    });

    entered_notify.notified().await;

    tokio::time::advance(Duration::from_millis(50)).await;
    let sup_fail = Arc::clone(&supervisor);
    let fail_handle = tokio::spawn(async move {
        let report = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
        sup_fail.report_failure(report).await
    });

    while supervisor.status().await != TransportStatus::Recovering {
        tokio::task::yield_now().await;
    }

    tokio::time::advance(Duration::from_millis(100)).await;
    assert_eq!(supervisor.status().await, TransportStatus::Recovering);

    unblock_notify.notify_one();

    let fail_res = fail_handle.await.unwrap().unwrap();
    match fail_res {
        RecoveryOutcome::Recovered { session, .. } => {
            assert_eq!(session.session_id(), "gen-1-recovered");
        }
        _ => panic!("Expected Recovered session under fresh deadline"),
    }

    let _ = planned_handle.await;
}

#[tokio::test]
async fn test_error_promotion_atomic_transition_retries() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let unblock_notify = Arc::new(tokio::sync::Notify::new());

    struct AttemptControlledRecovery {
        attempts: Arc<AtomicUsize>,
        entered_notify: Arc<tokio::sync::Notify>,
        unblock_notify: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl RealtimeRecovery for AttemptControlledRecovery {
        fn classify(&self, _cause: &RecoveryCause) -> RecoveryDisposition {
            RecoveryDisposition::Recoverable
        }

        fn classify_attempt_error(&self, _error: &RealtimeError) -> RecoveryDisposition {
            RecoveryDisposition::Recoverable
        }

        async fn recover(&self, _context: RecoveryContext<'_>) -> Result<RecoveredSession> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
            self.entered_notify.notify_one();
            if attempt == 1 {
                self.unblock_notify.notified().await;
                Err(RealtimeError::provider("transient planned failure"))
            } else {
                let session = Arc::new(StubSession::new(format!("gen-1-attempt-{}", attempt)));
                Ok(RecoveredSession::new(session, RecoveryContinuity::Reconnected))
            }
        }
    }

    let mock_rec = Arc::new(AttemptControlledRecovery {
        attempts: Arc::clone(&attempts),
        entered_notify: Arc::clone(&entered_notify),
        unblock_notify: Arc::clone(&unblock_notify),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(3).unwrap())
        .with_initial_delay(Duration::from_millis(10))
        .with_deadline(Duration::from_secs(5));

    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let sup_clone = Arc::clone(&supervisor);
    let planned_handle = tokio::spawn(async move {
        sup_clone
            .execute_planned_replacement(
                0,
                RecoveryCause::PlannedRotation { time_left: Some("30s".into()) },
            )
            .await
    });

    entered_notify.notified().await;

    let sup_fail = Arc::clone(&supervisor);
    let fail_handle = tokio::spawn(async move {
        let report = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
        sup_fail.report_failure(report).await
    });

    while supervisor.status().await != TransportStatus::Recovering {
        tokio::task::yield_now().await;
    }

    unblock_notify.notify_one();

    let fail_res = fail_handle.await.unwrap().unwrap();
    match fail_res {
        RecoveryOutcome::Recovered { session, .. } => {
            assert_eq!(session.session_id(), "gen-1-attempt-2");
        }
        _ => panic!("Expected Recovered session on retry after atomic error promotion transition"),
    }

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    let _ = planned_handle.await;
}

#[tokio::test]
async fn test_backoff_respects_max_delay_with_paused_time() {
    tokio::time::pause();

    let attempts = Arc::new(AtomicUsize::new(0));
    let timestamps = Arc::new(parking_lot::Mutex::new(Vec::new()));

    struct TimingRecovery {
        attempts: Arc<AtomicUsize>,
        timestamps: Arc<parking_lot::Mutex<Vec<tokio::time::Instant>>>,
    }

    #[async_trait]
    impl RealtimeRecovery for TimingRecovery {
        fn classify(&self, _cause: &RecoveryCause) -> RecoveryDisposition {
            RecoveryDisposition::Recoverable
        }

        fn classify_attempt_error(&self, _error: &RealtimeError) -> RecoveryDisposition {
            RecoveryDisposition::Recoverable
        }

        async fn recover(&self, _context: RecoveryContext<'_>) -> Result<RecoveredSession> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
            self.timestamps.lock().push(tokio::time::Instant::now());
            if attempt < 3 {
                Err(RealtimeError::provider("transient failure"))
            } else {
                let session = Arc::new(StubSession::new(format!("gen-1-attempt-{}", attempt)));
                Ok(RecoveredSession::new(session, RecoveryContinuity::Reconnected))
            }
        }
    }

    let mock_rec = Arc::new(TimingRecovery {
        attempts: Arc::clone(&attempts),
        timestamps: Arc::clone(&timestamps),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(3).unwrap())
        .with_initial_delay(Duration::from_millis(50))
        .with_max_delay(Duration::from_millis(60))
        .with_deadline(Duration::from_secs(5));

    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let sup_clone = Arc::clone(&supervisor);
    let fail_handle = tokio::spawn(async move {
        let report = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
        sup_clone.report_failure(report).await
    });

    let fail_res = fail_handle.await.unwrap().unwrap();
    assert!(matches!(fail_res, RecoveryOutcome::Recovered { .. }));

    let recorded = timestamps.lock().clone();
    assert_eq!(recorded.len(), 3);

    let delay_1_2 = recorded[1].duration_since(recorded[0]);
    assert!(
        delay_1_2 >= Duration::from_millis(50) && delay_1_2 <= Duration::from_millis(55),
        "Expected ~50ms delay, got {:?}",
        delay_1_2
    );

    let delay_2_3 = recorded[2].duration_since(recorded[1]);
    assert!(
        delay_2_3 >= Duration::from_millis(60) && delay_2_3 <= Duration::from_millis(65),
        "Expected ~60ms delay (clamped by max_delay), got {:?}",
        delay_2_3
    );
}

#[tokio::test]
async fn test_promoted_in_flight_timeout_with_max_attempts_one_gets_reactive_attempt() {
    tokio::time::pause();

    let attempts = Arc::new(AtomicUsize::new(0));
    let entered_notify = Arc::new(tokio::sync::Notify::new());

    struct SlowThenSucceedRecovery {
        attempts: Arc<AtomicUsize>,
        entered_notify: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl RealtimeRecovery for SlowThenSucceedRecovery {
        fn classify(&self, _cause: &RecoveryCause) -> RecoveryDisposition {
            RecoveryDisposition::Recoverable
        }

        fn classify_attempt_error(&self, _error: &RealtimeError) -> RecoveryDisposition {
            RecoveryDisposition::Recoverable
        }

        async fn recover(&self, _context: RecoveryContext<'_>) -> Result<RecoveredSession> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
            self.entered_notify.notify_one();
            if attempt == 1 {
                tokio::time::sleep(Duration::from_secs(60)).await;
                Err(RealtimeError::provider("should not reach here"))
            } else {
                let session =
                    Arc::new(StubSession::new(format!("reactive-gen-1-attempt-{}", attempt)));
                Ok(RecoveredSession::new(session, RecoveryContinuity::Reconnected))
            }
        }
    }

    let mock_rec = Arc::new(SlowThenSucceedRecovery {
        attempts: Arc::clone(&attempts),
        entered_notify: Arc::clone(&entered_notify),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(1).unwrap())
        .with_deadline(Duration::from_secs(10));

    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let sup_planned = Arc::clone(&supervisor);
    let planned_handle = tokio::spawn(async move {
        sup_planned
            .execute_planned_replacement(
                0,
                RecoveryCause::PlannedRotation { time_left: Some("2100ms".into()) },
            )
            .await
    });

    entered_notify.notified().await;
    tokio::time::advance(Duration::from_millis(50)).await;

    let sup_fail = Arc::clone(&supervisor);
    let fail_handle = tokio::spawn(async move {
        let report = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
        sup_fail.report_failure(report).await
    });

    while supervisor.status().await != TransportStatus::Recovering {
        tokio::task::yield_now().await;
    }

    tokio::time::advance(Duration::from_millis(60)).await;
    assert_ne!(
        supervisor.status().await,
        TransportStatus::Exhausted,
        "max_attempts=1 promoted to Recovering must get fresh reactive attempt, not exhaust"
    );

    let fail_res = fail_handle.await.unwrap().unwrap();
    match fail_res {
        RecoveryOutcome::Recovered { session, .. } => {
            assert!(
                session.session_id().starts_with("reactive-gen-1-attempt-"),
                "Expected reactive recovery session, got {}",
                session.session_id()
            );
        }
        _ => panic!("Expected Recovered under reactive budget, got {:?}", fail_res),
    }

    assert!(attempts.load(Ordering::SeqCst) >= 2);
    let _ = planned_handle.await;
}

#[tokio::test]
async fn test_stale_config_on_final_attempt_atomically_exhausts() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let unblock_notify = Arc::new(tokio::sync::Notify::new());

    struct BarrierSucceedRecovery {
        attempts: Arc<AtomicUsize>,
        entered_notify: Arc<tokio::sync::Notify>,
        unblock_notify: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl RealtimeRecovery for BarrierSucceedRecovery {
        fn classify(&self, _cause: &RecoveryCause) -> RecoveryDisposition {
            RecoveryDisposition::Recoverable
        }

        fn classify_attempt_error(&self, _error: &RealtimeError) -> RecoveryDisposition {
            RecoveryDisposition::Recoverable
        }

        async fn recover(&self, _context: RecoveryContext<'_>) -> Result<RecoveredSession> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
            self.entered_notify.notify_one();
            self.unblock_notify.notified().await;
            let session = Arc::new(StubSession::new(format!("candidate-attempt-{}", attempt)));
            Ok(RecoveredSession::new(session, RecoveryContinuity::Reconnected))
        }
    }

    let mock_rec = Arc::new(BarrierSucceedRecovery {
        attempts: Arc::clone(&attempts),
        entered_notify: Arc::clone(&entered_notify),
        unblock_notify: Arc::clone(&unblock_notify),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(1).unwrap())
        .with_deadline(Duration::from_secs(5));

    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let sup_clone = Arc::clone(&supervisor);
    let fail_handle = tokio::spawn(async move {
        let report = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
        sup_clone.report_failure(report).await
    });

    entered_notify.notified().await;
    {
        supervisor
            .core
            .write(|core| {
                core.config.revision += 1;
            })
            .await;
    }

    unblock_notify.notify_one();

    let fail_res = fail_handle.await.unwrap();
    assert_eq!(
        supervisor.status().await,
        TransportStatus::Exhausted,
        "stale config on final recovery attempt must terminalize to Exhausted"
    );
    assert!(fail_res.is_err());
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_promoted_in_flight_planned_error_with_max_attempts_one_gets_reactive_attempt() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let unblock_notify = Arc::new(tokio::sync::Notify::new());

    struct PromotedErrorRecovery {
        attempts: Arc<AtomicUsize>,
        entered_notify: Arc<tokio::sync::Notify>,
        unblock_notify: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl RealtimeRecovery for PromotedErrorRecovery {
        fn classify(&self, _cause: &RecoveryCause) -> RecoveryDisposition {
            RecoveryDisposition::Recoverable
        }

        fn classify_attempt_error(&self, _error: &RealtimeError) -> RecoveryDisposition {
            RecoveryDisposition::Recoverable
        }

        async fn recover(&self, _context: RecoveryContext<'_>) -> Result<RecoveredSession> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt == 1 {
                self.entered_notify.notify_one();
                self.unblock_notify.notified().await;
                Err(RealtimeError::provider("transient planned connection failure"))
            } else {
                let session =
                    Arc::new(StubSession::new(format!("reactive-gen-1-attempt-{}", attempt)));
                Ok(RecoveredSession::new(session, RecoveryContinuity::Reconnected))
            }
        }
    }

    let mock_rec = Arc::new(PromotedErrorRecovery {
        attempts: Arc::clone(&attempts),
        entered_notify: Arc::clone(&entered_notify),
        unblock_notify: Arc::clone(&unblock_notify),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(1).unwrap())
        .with_deadline(Duration::from_secs(5));

    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let sup_planned = Arc::clone(&supervisor);
    let planned_handle = tokio::spawn(async move {
        sup_planned
            .execute_planned_replacement(
                0,
                RecoveryCause::PlannedRotation { time_left: Some("30s".into()) },
            )
            .await
    });

    entered_notify.notified().await;

    let sup_fail = Arc::clone(&supervisor);
    let fail_handle = tokio::spawn(async move {
        let report = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
        sup_fail.report_failure(report).await
    });

    while supervisor.status().await != TransportStatus::Recovering {
        tokio::task::yield_now().await;
    }

    unblock_notify.notify_one();

    let fail_res = fail_handle.await.unwrap().unwrap();
    match fail_res {
        RecoveryOutcome::Recovered { session, .. } => {
            assert_eq!(session.session_id(), "reactive-gen-1-attempt-2");
        }
        _ => panic!("Expected Recovered session on reactive attempt, got {:?}", fail_res),
    }

    assert_eq!(supervisor.status().await, TransportStatus::Healthy);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    let _ = planned_handle.await;
}

#[tokio::test]
async fn test_promoted_in_flight_planned_stale_config_with_max_attempts_one_gets_reactive_attempt()
{
    let attempts = Arc::new(AtomicUsize::new(0));
    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let unblock_notify = Arc::new(tokio::sync::Notify::new());

    struct PromotedStaleRecovery {
        attempts: Arc<AtomicUsize>,
        entered_notify: Arc<tokio::sync::Notify>,
        unblock_notify: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl RealtimeRecovery for PromotedStaleRecovery {
        fn classify(&self, _cause: &RecoveryCause) -> RecoveryDisposition {
            RecoveryDisposition::Recoverable
        }

        fn classify_attempt_error(&self, _error: &RealtimeError) -> RecoveryDisposition {
            RecoveryDisposition::Recoverable
        }

        async fn recover(&self, _context: RecoveryContext<'_>) -> Result<RecoveredSession> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt == 1 {
                self.entered_notify.notify_one();
                self.unblock_notify.notified().await;
            }
            let session = Arc::new(StubSession::new(format!("gen-1-attempt-{}", attempt)));
            Ok(RecoveredSession::new(session, RecoveryContinuity::Reconnected))
        }
    }

    let mock_rec = Arc::new(PromotedStaleRecovery {
        attempts: Arc::clone(&attempts),
        entered_notify: Arc::clone(&entered_notify),
        unblock_notify: Arc::clone(&unblock_notify),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));

    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(1).unwrap())
        .with_deadline(Duration::from_secs(5));

    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let sup_planned = Arc::clone(&supervisor);
    let planned_handle = tokio::spawn(async move {
        sup_planned
            .execute_planned_replacement(
                0,
                RecoveryCause::PlannedRotation { time_left: Some("30s".into()) },
            )
            .await
    });

    entered_notify.notified().await;

    {
        supervisor
            .core
            .write(|core| {
                core.config.revision += 1;
            })
            .await;
    }

    let sup_fail = Arc::clone(&supervisor);
    let fail_handle = tokio::spawn(async move {
        let report = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
        sup_fail.report_failure(report).await
    });

    while supervisor.status().await != TransportStatus::Recovering {
        tokio::task::yield_now().await;
    }

    unblock_notify.notify_one();

    let fail_res = fail_handle.await.unwrap().unwrap();
    match fail_res {
        RecoveryOutcome::Recovered { session, .. } => {
            assert_eq!(session.session_id(), "gen-1-attempt-2");
        }
        _ => panic!("Expected Recovered session on reactive attempt, got {:?}", fail_res),
    }

    assert_eq!(supervisor.status().await, TransportStatus::Healthy);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    let _ = planned_handle.await;
}

#[test]
fn test_attempt_budget_planned_advancement_and_limit() {
    let mut budget = AttemptBudget::new(AttemptKind::Planned, 2);
    assert_eq!(budget.kind(), AttemptKind::Planned);
    assert_eq!(budget.max_attempts(), 2);
    assert!(!budget.is_at_limit());

    let att1 = budget.next_attempt();
    assert_eq!(att1.map(|n| n.get()), Some(1));
    assert!(!budget.is_at_limit());

    let att2 = budget.next_attempt();
    assert_eq!(att2.map(|n| n.get()), Some(2));
    assert!(budget.is_at_limit());

    let att3 = budget.next_attempt();
    assert_eq!(att3, None);
}

#[test]
fn test_attempt_budget_promotion_to_recovering() {
    let mut budget = AttemptBudget::new(AttemptKind::Planned, 1);
    let att1 = budget.next_attempt();
    assert_eq!(att1.map(|n| n.get()), Some(1));
    assert!(budget.is_at_limit());

    budget.promote_to_recovering(3);
    assert_eq!(budget.kind(), AttemptKind::Recovering);
    assert_eq!(budget.max_attempts(), 3);
    assert!(!budget.is_at_limit());

    assert_eq!(budget.next_attempt().map(|n| n.get()), Some(1));
    assert_eq!(budget.next_attempt().map(|n| n.get()), Some(2));
    assert_eq!(budget.next_attempt().map(|n| n.get()), Some(3));
    assert!(budget.is_at_limit());
    assert_eq!(budget.next_attempt(), None);
}

#[test]
fn test_attempt_budget_exponential_backoff_calculation() {
    let policy = RecoveryPolicy::default()
        .with_initial_delay(Duration::from_millis(100))
        .with_max_delay(Duration::from_millis(1000));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);

    let mut budget = AttemptBudget::new(AttemptKind::Recovering, 5);

    let _ = budget.next_attempt();
    assert_eq!(budget.compute_backoff(&policy, deadline), Duration::from_millis(100));

    let _ = budget.next_attempt();
    assert_eq!(budget.compute_backoff(&policy, deadline), Duration::from_millis(200));

    let _ = budget.next_attempt();
    assert_eq!(budget.compute_backoff(&policy, deadline), Duration::from_millis(400));

    let _ = budget.next_attempt();
    assert_eq!(budget.compute_backoff(&policy, deadline), Duration::from_millis(800));

    let _ = budget.next_attempt();
    assert_eq!(budget.compute_backoff(&policy, deadline), Duration::from_millis(1000));
}

#[test]
fn test_replacement_phase_methods() {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let cause = RecoveryCause::UnexpectedEof;
    let phase = ReplacementPhase::Recovering { cause, deadline };

    assert!(phase.is_recovering());
    assert!(matches!(phase.cause(), RecoveryCause::UnexpectedEof));
    assert_eq!(phase.deadline(), deadline);
    assert!(phase.remaining_duration() <= Duration::from_secs(5));
}

#[tokio::test]
async fn test_resumption_and_planned_replacement_serialization() {
    let policy = RecoveryPolicy::default();
    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let recover_count = Arc::new(AtomicUsize::new(0));
    let mock_rec = Arc::new(CoalescingRecovery {
        recover_count: Arc::clone(&recover_count),
        active_recoveries: Arc::new(AtomicUsize::new(0)),
        max_active_recoveries: Arc::new(AtomicUsize::new(0)),
    });
    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let barrier = Arc::new(crate::recovery::TestRecoveryBarrier::new());
    supervisor.set_recovery_barrier_for_testing(Arc::clone(&barrier));

    let unblock_resumption = Arc::new(tokio::sync::Notify::new());
    let unblock_resumption_clone = Arc::clone(&unblock_resumption);

    let resumption_started = Arc::new(tokio::sync::Notify::new());
    let resumption_started_clone = Arc::clone(&resumption_started);

    let sup = Arc::clone(&supervisor);
    let resumption_task = tokio::spawn(async move {
        let snapshot = sup.get_config().await;
        sup.execute_resumption_with(snapshot, move || async move {
            resumption_started_clone.notify_one();
            unblock_resumption_clone.notified().await;
            Ok(Arc::new(StubSession::new("gen-1-resumed")) as Arc<dyn RealtimeSession>)
        })
        .await
    });

    resumption_started.notified().await;

    let sup_planned = Arc::clone(&supervisor);
    let planned_task = tokio::spawn(async move {
        sup_planned
            .execute_planned_replacement(
                0,
                RecoveryCause::PlannedRotation { time_left: Some("30s".to_string()) },
            )
            .await
    });

    barrier.wait_until_recovery_flight_entering().await;

    assert_eq!(
        recover_count.load(Ordering::SeqCst),
        0,
        "planned candidate producer must not enter recover() while resumption holds the flight permit"
    );

    unblock_resumption.notify_one();

    let resumption_res = resumption_task.await.unwrap();
    assert!(resumption_res.is_ok(), "resumption should succeed");
    assert_eq!(resumption_res.unwrap().id, 1);

    let _ = planned_task.await;

    let active = supervisor.get_active_generation().await.unwrap();
    assert_eq!(active.id, 1);
}

#[tokio::test]
async fn test_planned_replacement_and_resumption_serialization() {
    let policy = RecoveryPolicy::default();
    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let recover_count = Arc::new(AtomicUsize::new(0));
    let mock_rec = Arc::new(CoalescingRecovery {
        recover_count: Arc::clone(&recover_count),
        active_recoveries: Arc::new(AtomicUsize::new(0)),
        max_active_recoveries: Arc::new(AtomicUsize::new(0)),
    });
    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let barrier = Arc::new(crate::recovery::TestRecoveryBarrier::new());
    supervisor.set_recovery_barrier_for_testing(Arc::clone(&barrier));

    let sup_planned = Arc::clone(&supervisor);
    let planned_task = tokio::spawn(async move {
        sup_planned
            .execute_planned_replacement(
                0,
                RecoveryCause::PlannedRotation { time_left: Some("30s".to_string()) },
            )
            .await
    });

    barrier.wait_until_planned_entered().await;

    let resumption_attempted = Arc::new(AtomicBool::new(false));
    let resumption_attempted_clone = Arc::clone(&resumption_attempted);

    let sup_resumption = Arc::clone(&supervisor);
    let resumption_task = tokio::spawn(async move {
        let snapshot = sup_resumption.get_config().await;
        sup_resumption
            .execute_resumption_with(snapshot, move || async move {
                resumption_attempted_clone.store(true, Ordering::SeqCst);
                Ok(Arc::new(StubSession::new("gen-2-resumed")) as Arc<dyn RealtimeSession>)
            })
            .await
    });

    barrier.wait_until_resumption_flight_entering().await;

    assert!(
        !resumption_attempted.load(Ordering::SeqCst),
        "resumption connect must not start while planned replacement holds the flight permit"
    );

    barrier.release();
    let _ = planned_task.await;
    let _ = resumption_task.await;
}

#[tokio::test]
async fn test_reactive_recovery_and_resumption_serialization() {
    let policy = RecoveryPolicy::default();
    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let recover_count = Arc::new(AtomicUsize::new(0));
    let mock_rec = Arc::new(CoalescingRecovery {
        recover_count: Arc::clone(&recover_count),
        active_recoveries: Arc::new(AtomicUsize::new(0)),
        max_active_recoveries: Arc::new(AtomicUsize::new(0)),
    });
    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let barrier = Arc::new(crate::recovery::TestRecoveryBarrier::new());
    supervisor.set_recovery_barrier_for_testing(Arc::clone(&barrier));

    let sup_reactive = Arc::clone(&supervisor);
    let reactive_task = tokio::spawn(async move {
        sup_reactive
            .report_failure(FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof })
            .await
    });

    barrier.wait_until_recovering_entered().await;

    let resumption_attempted = Arc::new(AtomicBool::new(false));
    let resumption_attempted_clone = Arc::clone(&resumption_attempted);

    let sup_resumption = Arc::clone(&supervisor);
    let resumption_task = tokio::spawn(async move {
        let snapshot = sup_resumption.get_config().await;
        sup_resumption
            .execute_resumption_with(snapshot, move || async move {
                resumption_attempted_clone.store(true, Ordering::SeqCst);
                Ok(Arc::new(StubSession::new("gen-2-resumed")) as Arc<dyn RealtimeSession>)
            })
            .await
    });

    barrier.wait_until_resumption_flight_entering().await;

    assert!(
        !resumption_attempted.load(Ordering::SeqCst),
        "resumption connect must not start while reactive recovery holds the flight permit"
    );

    barrier.release();
    let _ = reactive_task.await;
    let _ = resumption_task.await;
}

#[tokio::test]
async fn planned_replacement_after_graceful_end_returns_stale_without_recovering() {
    struct DetachRecovery;
    #[async_trait]
    impl RealtimeRecovery for DetachRecovery {
        fn classify(&self, _cause: &RecoveryCause) -> RecoveryDisposition {
            RecoveryDisposition::Recoverable
        }
        fn requires_detach_before_attach(&self) -> bool {
            true
        }
        async fn recover(&self, _ctx: RecoveryContext<'_>) -> Result<RecoveredSession> {
            panic!("recover must not be called on a gracefully ended generation");
        }
    }

    let policy = RecoveryPolicy::default();
    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let initial_session =
        Arc::new(StubSession::new("gen-0").with_recovery(Arc::new(DetachRecovery)));
    let supervisor = RecoverySupervisor::with_initial_session(policy, config, initial_session);
    let gen0 = supervisor.get_active_generation().await.unwrap();
    gen0.commit_graceful_end();

    let outcome = supervisor
        .execute_planned_replacement(
            0,
            RecoveryCause::PlannedRotation { time_left: Some("30s".to_string()) },
        )
        .await
        .expect("planned rotation after graceful end must return Stale");
    assert!(matches!(outcome, RecoveryOutcome::Stale(_)));
    assert!(matches!(
        supervisor.core.read().await.state,
        ManagedState::Live(LiveEpoch { mode: LiveMode::Serving { .. }, .. })
    ));
}

#[tokio::test]
async fn unsupported_complete_silently_preserves_inflight_planned_rotation() {
    let policy = RecoveryPolicy::default();
    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let initial_session = Arc::new(StubSession::new("gen-0"));
    let supervisor = RecoverySupervisor::with_initial_session(policy, config, initial_session);
    let txn = Arc::new(ReplacementTxn::new(
        1,
        1,
        ReplacementPhase::Planned {
            cause: RecoveryCause::PlannedRotation { time_left: Some("30s".to_string()) },
            deadline: tokio::time::Instant::now() + Duration::from_secs(10),
        },
    ));
    {
        supervisor
            .core
            .write(|core| {
                if let ManagedState::Live(LiveEpoch {
                    mode: LiveMode::Serving { planned }, ..
                }) = &mut core.state
                {
                    *planned = Some(Arc::clone(&txn));
                }
            })
            .await;
    }

    assert!(!supervisor.complete_silently().await.unwrap());
    assert!(
        !txn.cancel_token.is_cancelled(),
        "Ok(false) must not cancel an in-flight planned rotation"
    );
    let core = supervisor.core.read().await;
    assert!(matches!(
        &core.state,
        ManagedState::Live(LiveEpoch { mode: LiveMode::Serving { planned: Some(p) }, .. }) if p.id == 1
    ));
}

#[tokio::test]
async fn retire_rejected_candidate_falls_back_to_close_on_detach_timeout() {
    tokio::time::pause();
    let candidate = Arc::new(StubSession::new("hang").with_detach_behavior(DetachBehavior::Hang));
    let candidate_dyn: Arc<dyn RealtimeSession> = Arc::clone(&candidate) as _;
    retire_rejected_candidate(candidate_dyn).await;
    assert!(candidate.was_closed(), "timeout in suspend_detached must still invoke close()");
}

#[tokio::test]
async fn apply_attempt_result_waits_for_graceful_end_pending_and_refuses_premature_cutover() {
    let active_session =
        Arc::new(StubSession::new("gen-n").with_detach_behavior(DetachBehavior::DetachOk));
    let candidate_session =
        Arc::new(StubSession::new("gen-n-plus-1").with_detach_behavior(DetachBehavior::DetachOk));
    let ledger = EpochLedger::new();
    let active_gen = ledger.bind_generation(1, active_session.clone(), None, 0);
    assert!(active_gen.begin_graceful_end_pending());
    let txn = Arc::new(ReplacementTxn::new(
        10,
        1,
        ReplacementPhase::Planned {
            cause: RecoveryCause::PlannedRotation { time_left: None },
            deadline: tokio::time::Instant::now() + Duration::from_secs(5),
        },
    ));
    let core_cell = Arc::new(super::CoreCell::new(SupervisorCore {
        state: ManagedState::Live(LiveEpoch {
            generation: Arc::clone(&active_gen),
            ledger,
            mode: LiveMode::Serving { planned: Some(Arc::clone(&txn)) },
        }),
        config: ConfigSnapshot::default(),
        next_generation_id: 2,
        next_txn_id: 11,
        reconnected_epoch: Arc::new(AtomicU64::new(0)),
    }));
    let (generation_tx, generation_rx) = tokio::sync::watch::channel(1u64);

    let core_task = Arc::clone(&core_cell);
    let txn_task = Arc::clone(&txn);
    let cand_dyn: Arc<dyn RealtimeSession> = candidate_session.clone();
    let publish_task = tokio::spawn(async move {
        let ctx = AttemptContext {
            originating_gen_id: 1,
            kind: AttemptKind::Planned,
            attempt_idx: 1,
            max_attempts: 1,
            expected_revision: Some(0),
            recovery_impl: None,
        };
        RecoverySupervisor::apply_attempt_result(
            &core_task,
            &generation_tx,
            &txn_task,
            ctx,
            Ok(RecoveredSession::new(cand_dyn, RecoveryContinuity::Resumed)),
        )
        .await
    });

    tokio::task::yield_now().await;
    assert!(!publish_task.is_finished(), "must wait for graceful_end_pending before publishing");

    active_gen.commit_graceful_end();
    let transition = tokio::time::timeout(Duration::from_secs(2), publish_task)
        .await
        .expect("apply_attempt_result must wake when graceful_end commits")
        .unwrap();
    assert_eq!(transition, AttemptTransition::KeepServing);
    assert_eq!(*generation_rx.borrow(), 1, "must not publish generation N+1");
    assert!(!active_session.was_closed(), "must not close generation N");
    assert!(candidate_session.was_detached(), "rejected candidate must be retired cleanly");
}

#[tokio::test]
async fn execute_graceful_end_and_promoted_fatal_preserve_unwrapped_interaction_expired() {
    // 1. Direct `complete_silently` / `suspend_detached` failure with `InteractionExpired`
    // surfaces `RealtimeError::InteractionExpired` directly (not buried inside `WriteFailed`).
    let policy = RecoveryPolicy::default();
    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let expired_session = Arc::new(
        StubSession::new("gen-exp")
            .with_complete_expired()
            .with_detach_behavior(DetachBehavior::FailExpired),
    );
    let supervisor =
        RecoverySupervisor::with_initial_session(policy.clone(), config, expired_session);

    let err = supervisor.complete_silently().await.unwrap_err();
    assert!(matches!(err, RealtimeError::InteractionExpired), "got {err:?}");
    assert_eq!(err.kind(), "interaction_expired");

    let err = supervisor.suspend_detached().await.unwrap_err();
    assert!(matches!(err, RealtimeError::InteractionExpired), "got {err:?}");

    // 2. Terminal `Exhausted { terminal_error: Some(InteractionExpired) }` also surfaces
    // bare `InteractionExpired` on `admit_write`, `complete_silently`, and `suspend_detached`.
    supervisor
        .core
        .write(|c| c.terminate_exhausted(None, Some(RealtimeError::InteractionExpired)))
        .await;
    assert!(matches!(supervisor.admit_write().await, Err(RealtimeError::InteractionExpired)));
    assert!(matches!(supervisor.complete_silently().await, Err(RealtimeError::InteractionExpired)));
    assert!(matches!(supervisor.suspend_detached().await, Err(RealtimeError::InteractionExpired)));
}

#[tokio::test]
async fn promoted_planned_rotation_with_expired_cause_preserves_interaction_expired() {
    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let unblock_notify = Arc::new(tokio::sync::Notify::new());

    struct PromotedExpiredRecovery {
        entered_notify: Arc<tokio::sync::Notify>,
        unblock_notify: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl RealtimeRecovery for PromotedExpiredRecovery {
        fn classify(&self, cause: &RecoveryCause) -> RecoveryDisposition {
            match cause {
                RecoveryCause::ReadFailed(e) | RecoveryCause::WriteFailed(e)
                    if matches!(e.as_ref(), RealtimeError::InteractionExpired) =>
                {
                    RecoveryDisposition::Fatal
                }
                _ => RecoveryDisposition::Recoverable,
            }
        }

        fn classify_attempt_error(&self, _err: &RealtimeError) -> RecoveryDisposition {
            RecoveryDisposition::Recoverable
        }

        async fn recover(&self, _ctx: RecoveryContext<'_>) -> Result<RecoveredSession> {
            self.entered_notify.notify_one();
            self.unblock_notify.notified().await;
            Err(RealtimeError::connection("transient attach error"))
        }
    }

    let rec = Arc::new(PromotedExpiredRecovery {
        entered_notify: Arc::clone(&entered_notify),
        unblock_notify: Arc::clone(&unblock_notify),
    });
    let initial = Arc::new(StubSession::new("gen-0").with_recovery(rec));
    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(3).unwrap())
        .with_initial_delay(Duration::from_millis(5))
        .with_deadline(Duration::from_secs(5));
    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor = Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial));

    let sup_planned = Arc::clone(&supervisor);
    let planned_task = tokio::spawn(async move {
        sup_planned
            .execute_planned_replacement(
                0,
                RecoveryCause::PlannedRotation { time_left: Some("30s".into()) },
            )
            .await
    });
    entered_notify.notified().await;

    let sup_fail = Arc::clone(&supervisor);
    let fail_task = tokio::spawn(async move {
        sup_fail
            .report_failure(FailureReport {
                generation: 0,
                cause: RecoveryCause::ReadFailed(Arc::new(RealtimeError::InteractionExpired)),
            })
            .await
    });

    while supervisor.status().await != TransportStatus::Recovering {
        tokio::task::yield_now().await;
    }
    unblock_notify.notify_one();

    let err = fail_task.await.unwrap().unwrap_err();
    assert!(
        matches!(err, RealtimeError::InteractionExpired),
        "expected InteractionExpired, got {err:?}"
    );
    assert!(matches!(supervisor.admit_write().await, Err(RealtimeError::InteractionExpired)));
    let _ = planned_task.await;
}

#[tokio::test]
async fn pre_transport_refusals_do_not_poison_healthy_supervisor() {
    struct FatalWriteRecovery;
    #[async_trait]
    impl RealtimeRecovery for FatalWriteRecovery {
        fn classify(&self, _cause: &RecoveryCause) -> RecoveryDisposition {
            RecoveryDisposition::Fatal
        }
        async fn recover(&self, _ctx: RecoveryContext<'_>) -> Result<RecoveredSession> {
            panic!("pre-transport refusal must never trigger recovery");
        }
    }

    let policy = RecoveryPolicy::default();
    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let session = Arc::new(StubSession::new("gen-0").with_recovery(Arc::new(FatalWriteRecovery)));
    let supervisor = RecoverySupervisor::with_initial_session(policy, config, session);
    let liveness = supervisor.subscribe_liveness();
    assert_eq!(*liveness.borrow(), crate::recovery::TransportLiveness::Healthy { generation: 0 });

    for refusal in [
        RealtimeError::config("duplex mid-session text unsupported"),
        RealtimeError::audio("odd pcm16 byte length"),
    ] {
        let err = supervisor
            .invoke_write_scoped(None, move |_| async move { Err::<(), _>(refusal) })
            .await
            .unwrap_err();
        assert_eq!(err.delivery_certainty(), Some(DeliveryCertainty::NotAttempted));
        assert!(err.is_pre_transport_refusal(), "got {err:?}");
        assert_eq!(supervisor.status().await, TransportStatus::Healthy);
        assert_eq!(
            *liveness.borrow(),
            crate::recovery::TransportLiveness::Healthy { generation: 0 }
        );
    }

    // Subsequent valid writes succeed on the same generation.
    let res = supervisor.invoke_write_scoped(None, |_| async { Ok(42usize) }).await.unwrap();
    assert_eq!(res, Some(42));
    assert_eq!(supervisor.get_active_generation().await.unwrap().id, 0);
}

// --- Proptest algebraic state-machine law suites ---

fn arb_gen_event() -> impl Strategy<Value = GenerationEvent> {
    prop_oneof![
        Just(GenerationEvent::BeginGracefulEnd),
        Just(GenerationEvent::AbortGracefulEnd),
        Just(GenerationEvent::CommitGracefulEnd),
        Just(GenerationEvent::Fail),
    ]
}

#[derive(Debug, Clone, Copy)]
enum CoreCmd {
    SetInitial,
    BumpConfig,
    BeginGracefulPending,
    AbortGracefulPending,
    CommitGracefulEnd,
    FinalizeGracefulEnd,
    PublishReplacement { stale_rev: bool },
    TerminateExpired,
    CloseAll,
}

fn arb_core_cmd() -> impl Strategy<Value = CoreCmd> {
    prop_oneof![
        Just(CoreCmd::SetInitial),
        Just(CoreCmd::BumpConfig),
        Just(CoreCmd::BeginGracefulPending),
        Just(CoreCmd::AbortGracefulPending),
        Just(CoreCmd::CommitGracefulEnd),
        Just(CoreCmd::FinalizeGracefulEnd),
        any::<bool>().prop_map(|stale_rev| CoreCmd::PublishReplacement { stale_rev }),
        Just(CoreCmd::TerminateExpired),
        Just(CoreCmd::CloseAll),
    ]
}

proptest! {
    #[test]
    fn prop_generation_phase_laws(
        events in prop::collection::vec(arb_gen_event(), 1..40),
        session_ended_at in prop::option::of(0usize..40),
    ) {
        let stub = Arc::new(StubSession::new("prop-gen"));
        let generation = SessionGeneration::new(0, stub.clone());
        let mut saw_terminal: Option<GenerationPhase> = None;

        for (idx, ev) in events.into_iter().enumerate() {
            if session_ended_at == Some(idx) {
                stub.gracefully_ended.store(true, Ordering::Release);
            }

            let before = generation.phase();
            match ev {
                GenerationEvent::BeginGracefulEnd => {
                    let _ = generation.begin_graceful_end_pending();
                }
                GenerationEvent::AbortGracefulEnd => {
                    generation.clear_graceful_end_pending();
                }
                GenerationEvent::CommitGracefulEnd => {
                    generation.commit_graceful_end();
                }
                GenerationEvent::Fail => {
                    let _ = generation.fail();
                }
            }
            let after = generation.phase();

            // Law 1 (Absorbing terminals): once GracefulEnded or Failed is reached,
            // no event sequence ever escapes it.
            if let Some(term) = saw_terminal {
                prop_assert_eq!(after, term);
            }
            if matches!(after, GenerationPhase::GracefulEnded | GenerationPhase::Failed) {
                saw_terminal = Some(after);
            }

            // Law 2 (`GracefulEndPending` always resolves on any resolution event):
            if before == GenerationPhase::GracefulEndPending {
                match ev {
                    GenerationEvent::AbortGracefulEnd => prop_assert_eq!(after, GenerationPhase::Open),
                    GenerationEvent::CommitGracefulEnd => prop_assert_eq!(after, GenerationPhase::GracefulEnded),
                    GenerationEvent::Fail => prop_assert_eq!(after, GenerationPhase::Failed),
                    GenerationEvent::BeginGracefulEnd => prop_assert_eq!(after, GenerationPhase::GracefulEndPending),
                }
            }

            // Law 3 (Writes admitted strictly in `Open` with non-ended session):
            let expected_writable =
                after == GenerationPhase::Open && !stub.is_gracefully_ended();
            prop_assert_eq!(generation.is_writable(), expected_writable);
        }
    }

    #[test]
    fn prop_supervisor_core_monotonicity_and_terminal_laws(
        cmds in prop::collection::vec(arb_core_cmd(), 1..50),
    ) {
        let epoch = Arc::new(AtomicU64::new(0));
        let mut core = SupervisorCore {
            state: ManagedState::Uninitialized,
            config: ConfigSnapshot::default(),
            next_generation_id: 0,
            next_txn_id: 1,
            reconnected_epoch: Arc::clone(&epoch),
        };

        let mut terminal_locked = false;
        let mut prev_next_gen = core.next_generation_id;
        let mut prev_epoch = epoch.load(Ordering::Acquire);

        for cmd in cmds {
            match cmd {
                CoreCmd::SetInitial => {
                    if let Ok((_, effects)) =
                        core.set_initial_session(Arc::new(StubSession::new("g0")))
                    {
                        let _ = effects;
                    }
                }
                CoreCmd::BumpConfig => {
                    core.config.revision = core.config.revision.wrapping_add(1);
                }
                CoreCmd::BeginGracefulPending => {
                    if let Some(active) = core.state.active_generation() {
                        let _ = active.begin_graceful_end_pending();
                    }
                }
                CoreCmd::AbortGracefulPending => {
                    if let Some(active) = core.state.active_generation() {
                        active.clear_graceful_end_pending();
                    }
                }
                CoreCmd::CommitGracefulEnd => {
                    if let Some(active) = core.state.active_generation() {
                        active.commit_graceful_end();
                    }
                }
                CoreCmd::FinalizeGracefulEnd => {
                    if let Some(id) = core.state.active_generation().map(|g| g.id) {
                        let (_, effects) = core.finalize_graceful_end(id);
                        let _ = effects;
                    }
                }
                CoreCmd::PublishReplacement { stale_rev } => {
                    let rev = if stale_rev {
                        core.config.revision.wrapping_add(1)
                    } else {
                        core.config.revision
                    };
                    if let Ok((_, effects)) =
                        core.publish_replacement(Arc::new(StubSession::new("gn")), rev)
                    {
                        let _ = effects;
                    }
                }
                CoreCmd::TerminateExpired => {
                    if !core.state.is_terminal() {
                        core.terminate_exhausted(None, Some(RealtimeError::InteractionExpired));
                    }
                }
                CoreCmd::CloseAll => {
                    if !core.state.is_terminal() {
                        let effects = core.close_all();
                        let _ = effects;
                    }
                }
            }

            // Law 1: Once terminal, never leaves Terminal and never admits writes.
            if terminal_locked {
                prop_assert!(core.state.is_terminal());
                prop_assert!(core.admit_write().is_err());
            }
            if core.state.is_terminal() {
                terminal_locked = true;
                prop_assert!(core.admit_write().is_err());
            }
            if matches!(core.state, ManagedState::Uninitialized | ManagedState::Terminal { .. }) {
                prop_assert!(core.state.call_ledger().is_none());
            }

            // Law 2: Generation IDs and reconnected epochs are monotonically non-decreasing.
            let cur_next_gen = core.next_generation_id;
            let cur_epoch = epoch.load(Ordering::Acquire);
            prop_assert!(cur_next_gen >= prev_next_gen);
            prop_assert!(cur_epoch >= prev_epoch);
            prev_next_gen = cur_next_gen;
            prev_epoch = cur_epoch;

            // Law 3: `admit_write()` succeeds iff `Serving` with `generation.phase() == Open`.
            let expected_admit = matches!(
                &core.state,
                ManagedState::Live(LiveEpoch {
                    generation,
                    mode: LiveMode::Serving { .. },
                    ..
                }) if generation.phase() == GenerationPhase::Open
                    && !generation.session.is_gracefully_ended()
            );
            prop_assert_eq!(core.admit_write().is_ok(), expected_admit);
            prop_assert_eq!(
                matches!(core.liveness(), crate::recovery::TransportLiveness::Healthy { .. }),
                expected_admit
            );
        }
    }
}

proptest! {
    /// Verifies the 4 universal algebraic laws of `CallLedger` over arbitrary
    /// operation words:
    /// 1. Monotone Settlement (first-write-wins; `answer_in_flight` promotes `InFlight -> Answered`
    ///    without fabricating unseen slots).
    /// 2. Linear Capability Non-Interference (`rollback_claim` with a wrong `claim_seq` is a no-op).
    /// 3. Absorbing Top (`EpochLedger` drop transitions to `Sealed`, where all mutations are identities).
    /// 4. Lexicographic Eviction (`len() <= cap`, never evicting `InFlight` while any `Answered` exists).
    #[test]
    fn prop_call_ledger_algebraic_laws(
        ops in prop::collection::vec((0u8..7u8, 0u8..8u8), 1..100),
    ) {
        let cap = 4usize;
        let mut owner = Some(EpochLedger::with_capacity(cap));
        let shared = owner.as_ref().unwrap().shared();
        let mut claims: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
        let mut step_idx = 0u64;

        for (op, idx) in ops {
            step_idx += 1;
            let id = format!("k{idx}");
            let mut ledger = shared.lock();
            if ledger.is_sealed() {
                // Law 3: Absorbing Top.
                prop_assert_eq!(ledger.len(), 0);
                prop_assert_eq!(ledger.admit(&id), CallAdmission::Deliver { claim_seq: None });
                ledger.answer(ToolWrite::response(ToolResponse::new(&id, serde_json::json!({ "s": step_idx }))));
                ledger.answer_in_flight(ToolWrite::output_only(&id, serde_json::json!({ "s": step_idx })));
                ledger.rollback_claim(&id, 0);
                ledger.cancel_one(&id);
                prop_assert_eq!(ledger.len(), 0);
                prop_assert!(ledger.is_sealed());
                continue;
            }

            let prev_slot = ledger.slot(&id).cloned();
            let in_flight_ids: Vec<String> = (0u8..8u8)
                .map(|i| format!("k{i}"))
                .filter(|k| matches!(ledger.slot(k), Some(CallSlot::InFlight { .. })))
                .collect();
            let has_answered = (0u8..8u8)
                .map(|i| format!("k{i}"))
                .any(|k| matches!(ledger.slot(&k), Some(CallSlot::Answered { .. })));

            match op {
                0 => {
                    let admission = ledger.admit(&id);
                    if let CallAdmission::Deliver { claim_seq: Some(seq) } = admission {
                        claims.insert(id.clone(), seq);
                        // Law 4: admitting a fresh key while any Answered exists never evicts InFlight.
                        if prev_slot.is_none() && has_answered {
                            for live in &in_flight_ids {
                                let still_in_flight = matches!(
                                    ledger.slot(live),
                                    Some(CallSlot::InFlight { .. })
                                );
                                prop_assert!(still_in_flight);
                            }
                        }
                    } else if let Some(CallSlot::Answered { write, .. }) = prev_slot {
                        prop_assert_eq!(admission, CallAdmission::Reanswer(write));
                    } else {
                        prop_assert_eq!(admission, CallAdmission::Duplicate);
                    }
                }
                1 => {
                    let write = ToolWrite::response(ToolResponse::new(
                        &id,
                        serde_json::json!({ "step": step_idx }),
                    ));
                    ledger.answer(write.clone());
                    // Law 1: first-write-wins.
                    if let Some(CallSlot::Answered { write: prev, .. }) = prev_slot {
                        prop_assert_eq!(ledger.admit(&id), CallAdmission::Reanswer(prev));
                    } else {
                        prop_assert_eq!(ledger.admit(&id), CallAdmission::Reanswer(write));
                    }
                }
                2 => {
                    let write = ToolWrite::output_only(&id, serde_json::json!({ "step": step_idx }));
                    ledger.answer_in_flight(write.clone());
                    match prev_slot {
                        Some(CallSlot::Answered { write: prev, .. }) => {
                            prop_assert_eq!(ledger.admit(&id), CallAdmission::Reanswer(prev));
                        }
                        Some(CallSlot::InFlight { .. }) => {
                            prop_assert_eq!(ledger.admit(&id), CallAdmission::Reanswer(write));
                        }
                        None => {
                            prop_assert!(ledger.slot(&id).is_none());
                        }
                    }
                }
                3 => {
                    let seq = claims.get(&id).copied().unwrap_or(0);
                    ledger.rollback_claim(&id, seq);
                    if let Some(CallSlot::Answered { write: prev, .. }) = prev_slot {
                        prop_assert_eq!(ledger.admit(&id), CallAdmission::Reanswer(prev));
                    }
                }
                4 => {
                    // Law 2: wrong claim_seq never mutates any slot.
                    let wrong_seq = claims.get(&id).copied().unwrap_or(0).wrapping_add(1);
                    ledger.rollback_claim(&id, wrong_seq);
                    prop_assert_eq!(ledger.slot(&id).cloned(), prev_slot);
                }
                5 => {
                    ledger.cancel_one(&id);
                    prop_assert!(ledger.slot(&id).is_none());
                }
                _ => {
                    drop(ledger);
                    owner.take();
                    prop_assert!(shared.lock().is_sealed());
                    prop_assert_eq!(shared.lock().len(), 0);
                    continue;
                }
            }
            prop_assert!(ledger.len() <= cap);
        }

        // Empty call IDs never pollute the ledger.
        let mut ledger = shared.lock();
        if !ledger.is_sealed() {
            let before = ledger.len();
            prop_assert_eq!(ledger.admit(""), CallAdmission::Deliver { claim_seq: None });
            prop_assert_eq!(ledger.len(), before);
        }
    }
}

#[test]
fn call_ledger_confirmation_pending_upgrades_and_answer_claim_is_linear() {
    let owner = EpochLedger::with_capacity(4);
    let shared = owner.shared();
    let mut ledger = shared.lock();
    assert!(matches!(ledger.admit("held"), CallAdmission::Deliver { claim_seq: Some(_) }));
    let held = ToolWrite::output_only("held", adk_core::confirmation_pending_response("approve"));
    let final_a = ToolWrite::output_only("held", serde_json::json!({ "ok": 1 }));
    let final_b = ToolWrite::output_only("held", serde_json::json!({ "ok": 2 }));
    ledger.answer(held.clone());
    assert_eq!(ledger.admit("held"), CallAdmission::Reanswer(held));
    // ConfirmationPending < Final upgrades once; subsequent Final or ConfirmationPending loses.
    ledger.answer(final_a.clone());
    ledger.answer(final_b);
    ledger.answer(ToolWrite::output_only(
        "held",
        adk_core::confirmation_pending_response("late hold"),
    ));
    assert_eq!(ledger.admit("held"), CallAdmission::Reanswer(final_a));

    // answer_claim respects unforgeable claim_seq.
    let CallAdmission::Deliver { claim_seq: Some(seq) } = ledger.admit("ni") else {
        panic!("expected Deliver with claim_seq");
    };
    let unknown = ToolWrite::output_only("ni", adk_core::outcome_unknown_response("interrupted"));
    ledger.answer_claim(seq.wrapping_add(1), unknown.clone());
    assert_eq!(ledger.admit("ni"), CallAdmission::Duplicate);
    ledger.answer_claim(seq, unknown.clone());
    assert_eq!(ledger.admit("ni"), CallAdmission::Reanswer(unknown));

    // take_lease is exclusive: granted once for Unleased InFlight, None otherwise or when sealed.
    let CallAdmission::Deliver { claim_seq: Some(lease_seq) } = ledger.admit("exclusive") else {
        panic!("expected Deliver with claim_seq");
    };
    assert_eq!(ledger.take_lease("exclusive"), Some(lease_seq));
    assert_eq!(ledger.take_lease("exclusive"), None);
    assert_eq!(ledger.take_lease("missing"), None);
    assert_eq!(ledger.take_lease("held"), None);
    drop(ledger);
    drop(owner);
    assert_eq!(shared.lock().take_lease("exclusive"), None);
}

#[test]
fn supervisor_core_managed_state_owns_call_ledger_across_lifecycle() {
    let make_core = || SupervisorCore {
        state: ManagedState::Uninitialized,
        config: ConfigSnapshot::default(),
        next_generation_id: 0,
        next_txn_id: 1,
        reconnected_epoch: Arc::new(AtomicU64::new(0)),
    };
    let recover = |core: &mut SupervisorCore, gen_id: u64, cont: RecoveryContinuity, name: &str| {
        let TxnStep::Await { txn, .. } = core.begin_reactive_recovery(
            FailureReport { generation: gen_id, cause: RecoveryCause::UnexpectedEof },
            tokio::time::Instant::now(),
            Duration::from_secs(5),
        ) else {
            panic!("expected Recovering transition");
        };
        let ctx = AttemptContext {
            originating_gen_id: gen_id,
            kind: AttemptKind::Recovering,
            attempt_idx: 1,
            max_attempts: 3,
            expected_revision: Some(0),
            recovery_impl: None,
        };
        let cand: Arc<dyn RealtimeSession> = Arc::new(StubSession::new(name));
        let step = core.step_attempt_result(&txn, &ctx, &Ok(RecoveredSession::new(cand, cont)));
        assert!(matches!(
            step,
            Step::Ready(AttemptDecision { transition: AttemptTransition::Published, .. })
        ));
    };

    let mut core = make_core();
    assert!(core.state.call_ledger().is_none());
    let (g0, _) = core.set_initial_session(Arc::new(StubSession::new("s0"))).unwrap();
    let ledger0 = core.state.call_ledger().unwrap();
    assert!(Arc::ptr_eq(&ledger0, &g0.call_ledger));
    assert!(matches!(ledger0.lock().admit("c1"), CallAdmission::Deliver { claim_seq: Some(_) }));

    // Serving -> Recovering -> Serving(Resumed) keeps the exact same EpochLedger in place.
    recover(&mut core, g0.id, RecoveryContinuity::Resumed, "s1");
    let ledger_res = core.state.call_ledger().unwrap();
    assert!(Arc::ptr_eq(&ledger0, &ledger_res));
    assert_eq!(ledger_res.lock().admit("c1"), CallAdmission::Duplicate);
    let expected = ToolWrite::output_only("c1", serde_json::json!({ "ok": 1 }));
    ledger_res.lock().answer(expected.clone());
    assert_eq!(ledger_res.lock().admit("c1"), CallAdmission::Reanswer(expected));

    // Serving -> Recovering -> Serving(Reconnected) drops + seals old EpochLedger and allocates a fresh one.
    recover(&mut core, 1, RecoveryContinuity::Reconnected, "s2");
    let ledger_rec = core.state.call_ledger().unwrap();
    assert!(!Arc::ptr_eq(&ledger0, &ledger_rec));
    assert!(ledger0.lock().is_sealed());
    assert_eq!(ledger0.lock().len(), 0);
    assert!(matches!(ledger_rec.lock().admit("c1"), CallAdmission::Deliver { claim_seq: Some(_) }));

    // Every Terminal transition seals the ledger and drops it from ManagedState.
    let mut c_close = make_core();
    let (gc, _) = c_close.set_initial_session(Arc::new(StubSession::new("c"))).unwrap();
    let _ = c_close.close_all();
    assert!(gc.call_ledger.lock().is_sealed());
    assert!(c_close.state.call_ledger().is_none());

    let mut c_exh = make_core();
    let (ge, _) = c_exh.set_initial_session(Arc::new(StubSession::new("e"))).unwrap();
    c_exh.terminate_exhausted(None, None);
    assert!(ge.call_ledger.lock().is_sealed());
    assert!(c_exh.state.call_ledger().is_none());

    let mut c_fin = make_core();
    let (gf, _) = c_fin.set_initial_session(Arc::new(StubSession::new("f"))).unwrap();
    gf.commit_graceful_end();
    assert!(c_fin.finalize_graceful_end(gf.id).0);
    assert!(gf.call_ledger.lock().is_sealed());
    assert!(c_fin.state.call_ledger().is_none());
}

#[tokio::test]
async fn runner_idempotent_recovery_and_causal_reanswer_order() {
    struct ResumedRecovery(Arc<AtomicUsize>);
    #[async_trait]
    impl RealtimeRecovery for ResumedRecovery {
        fn classify(&self, _cause: &RecoveryCause) -> RecoveryDisposition {
            RecoveryDisposition::Recoverable
        }
        async fn recover(&self, _ctx: RecoveryContext<'_>) -> Result<RecoveredSession> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(RecoveredSession::new(
                Arc::new(StubSession::new("resumed-s1")),
                RecoveryContinuity::Resumed,
            ))
        }
    }
    let make_fc = |id: &str| crate::events::ServerEvent::FunctionCallDone {
        event_id: format!("e-{id}"),
        response_id: "r1".into(),
        item_id: "i1".into(),
        output_index: 0,
        call_id: id.into(),
        name: "lookup".into(),
        arguments: serde_json::json!({}),
    };
    let model: Arc<dyn crate::model::RealtimeModel> = Arc::new(StubModel);

    // 5a (CALM at-most-once): failed write of a computed output promotes InFlight -> Answered
    // so replay re-answers instead of re-executing side effects.
    let runner =
        crate::runner::RealtimeRunner::builder().model(Arc::clone(&model)).build().unwrap();
    runner
        .set_initial_session(Arc::new(
            StubSession::new("s0")
                .with_recovery(Arc::new(ResumedRecovery(Arc::new(AtomicUsize::new(0)))))
                .with_on_send_tool_response(|_| Err(RealtimeError::NotConnected)),
        ))
        .await
        .unwrap();
    let gen0 = runner.active_generation().await.unwrap();
    assert!(runner.classify_polled_event(&gen0, make_fc("keep")).is_some());
    assert!(runner.classify_polled_event(&gen0, make_fc("computed")).is_some());
    let computed_out = serde_json::json!({ "dispatched": true });
    assert!(
        runner
            .send_tool_response(ToolResponse::new("computed", computed_out.clone()))
            .await
            .is_err()
    );
    assert!(runner.classify_polled_event(&gen0, make_fc("keep")).is_none());
    assert!(matches!(
        gen0.call_ledger.lock().admit("computed"),
        CallAdmission::Reanswer(write) if write.response.output == computed_out
    ));

    // 5b (Linear non-interference): dropping a blocked send_tool_response cannot erase
    // an active InFlight claim, while dropping the owning ExecutionLease rolls it back.
    let entered = Arc::new(tokio::sync::Notify::new());
    let drop_runner =
        crate::runner::RealtimeRunner::builder().model(Arc::clone(&model)).build().unwrap();
    drop_runner
        .set_initial_session(Arc::new(
            StubSession::new("s-drop").with_blocking_send_tool_response(Arc::clone(&entered)),
        ))
        .await
        .unwrap();
    let drop_gen = drop_runner.active_generation().await.unwrap();
    assert!(drop_runner.classify_polled_event(&drop_gen, make_fc("c_live")).is_some());
    let live_lease = crate::runner::ExecutionLease::claim(&drop_gen.call_ledger, "c_live")
        .expect("fresh InFlight claim must grant one exclusive lease");
    assert!(crate::runner::ExecutionLease::claim(&drop_gen.call_ledger, "c_live").is_none());
    {
        let entered_fut = entered.notified();
        tokio::pin!(entered_fut);
        entered_fut.as_mut().enable();
        let send_fut =
            drop_runner.send_tool_response(ToolResponse::new("c_live", serde_json::json!({})));
        tokio::pin!(send_fut);
        tokio::select! {
            _ = entered_fut => {}
            _ = &mut send_fut => panic!("blocking send_tool_response must not complete"),
        }
    }
    assert!(drop_runner.classify_polled_event(&drop_gen, make_fc("c_live")).is_none());
    drop(crate::runner::ExecutionLease::new(Arc::clone(&drop_gen.call_ledger), "c_live", u64::MAX));
    assert!(drop_runner.classify_polled_event(&drop_gen, make_fc("c_live")).is_none());
    drop(live_lease);
    assert!(drop_runner.classify_polled_event(&drop_gen, make_fc("c_live")).is_some());

    // Dropping a non-idempotent ExecutionLease after start settles outcome_unknown
    // strictly for the matching claim_seq.
    assert!(drop_runner.classify_polled_event(&drop_gen, make_fc("c_nonidem")).is_some());
    let mut ni_lease = crate::runner::ExecutionLease::claim(&drop_gen.call_ledger, "c_nonidem")
        .expect("fresh non-idempotent claim must grant one exclusive lease");
    {
        let mut wrong_lease = crate::runner::ExecutionLease::new(
            Arc::clone(&drop_gen.call_ledger),
            "c_nonidem",
            u64::MAX,
        );
        wrong_lease.mark_non_idempotent_started("dispatch");
    }
    assert_eq!(drop_gen.call_ledger.lock().admit("c_nonidem"), CallAdmission::Duplicate);
    ni_lease.mark_non_idempotent_started("dispatch");
    drop(ni_lease);
    assert!(matches!(
        drop_gen.call_ledger.lock().admit("c_nonidem"),
        CallAdmission::Reanswer(write) if adk_core::is_outcome_unknown(&write.response.output)
    ));

    // 5c (Suppressed delivery): ToolDelivery::Suppressed leaves InFlight untouched.
    let sup_runner =
        crate::runner::RealtimeRunner::builder().model(Arc::clone(&model)).build().unwrap();
    sup_runner
        .set_initial_session(Arc::new(StubSession::new("s-sup").with_suppressed_tool_delivery()))
        .await
        .unwrap();
    let sup_gen = sup_runner.active_generation().await.unwrap();
    assert!(sup_runner.classify_polled_event(&sup_gen, make_fc("sup")).is_some());
    sup_runner
        .send_tool_response(ToolResponse::new("sup", serde_json::json!({ "unsent": true })))
        .await
        .unwrap();
    assert_eq!(sup_gen.call_ledger.lock().admit("sup"), CallAdmission::Duplicate);

    // 5d (Monoidal FIFO Reanswer order + OutputOnly fidelity + report_failure).
    let resp_calls = Arc::new(AtomicUsize::new(0));
    let sent_order = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
    let recovered = Arc::new(AtomicUsize::new(0));
    let done_notify = Arc::new(tokio::sync::Notify::new());
    let resp_clone = Arc::clone(&resp_calls);
    let order_clone = Arc::clone(&sent_order);
    let notify_clone = Arc::clone(&done_notify);
    let out_runner =
        crate::runner::RealtimeRunner::builder().model(Arc::clone(&model)).build().unwrap();
    out_runner
        .set_initial_session(Arc::new(
            StubSession::new("s-out")
                .with_recovery(Arc::new(ResumedRecovery(Arc::clone(&recovered))))
                .with_delayed_output("c1", Duration::from_millis(15))
                .with_on_send_tool_response(move |_| {
                    resp_clone.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
                .with_on_send_tool_output(move |resp| {
                    let mut order = order_clone.lock();
                    order.push(resp.call_id);
                    if order.len() == 4 {
                        notify_clone.notify_one();
                        Err(RealtimeError::NotConnected)
                    } else {
                        Ok(())
                    }
                }),
        ))
        .await
        .unwrap();
    let out_gen = out_runner.active_generation().await.unwrap();
    assert!(out_runner.classify_polled_event(&out_gen, make_fc("c1")).is_some());
    assert!(out_runner.classify_polled_event(&out_gen, make_fc("c2")).is_some());
    out_runner.send_tool_result("c1", serde_json::json!({ "n": 1 })).await.unwrap();
    out_runner.send_tool_result("c2", serde_json::json!({ "n": 2 })).await.unwrap();
    let reanswer_done = done_notify.notified();
    tokio::pin!(reanswer_done);
    reanswer_done.as_mut().enable();
    assert!(out_runner.classify_polled_event(&out_gen, make_fc("c1")).is_none());
    assert!(out_runner.classify_polled_event(&out_gen, make_fc("c2")).is_none());
    tokio::time::timeout(Duration::from_secs(2), reanswer_done)
        .await
        .expect("Reanswer queue must drain both replayed calls via send_tool_output_checked");
    assert_eq!(resp_calls.load(Ordering::SeqCst), 0);
    assert_eq!(*sent_order.lock(), vec!["c1", "c2", "c1", "c2"]);
    tokio::time::timeout(Duration::from_secs(2), async {
        while recovered.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("Reanswer write failure must trigger managed recovery");

    // 5e (cancelled followup_token skips arming; arm_followup: false preserves a sibling flag).
    let create_calls = Arc::new(AtomicUsize::new(0));
    let sibling_runner = crate::runner::RealtimeRunner::builder().model(model).build().unwrap();
    sibling_runner
        .set_initial_session(Arc::new(
            StubSession::new("s-sibling").with_create_response_counter(Arc::clone(&create_calls)),
        ))
        .await
        .unwrap();
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    crate::runner::ToolEvalOutcome::output(serde_json::json!({ "ok": false }))
        .settle(&sibling_runner, "cancelled_followup", None, Some(&cancelled))
        .await
        .unwrap();
    sibling_runner.respond_after_tools().await.unwrap();
    assert_eq!(
        create_calls.load(Ordering::SeqCst),
        0,
        "cancelled followup_token must suppress pending_tool_response arming"
    );
    sibling_runner.send_tool_result("sibling_ok", serde_json::json!({ "ok": true })).await.unwrap();
    crate::runner::ToolEvalOutcome::Output {
        value: serde_json::json!({ "withdrawn": true }),
        arm_followup: false,
    }
    .settle(&sibling_runner, "withdrawn", None, None)
    .await
    .unwrap();
    sibling_runner.respond_after_tools().await.unwrap();
    assert_eq!(
        create_calls.load(Ordering::SeqCst),
        1,
        "arm_followup: false must not clobber a sibling tool's pending_tool_response flag"
    );
}

#[tokio::test]
async fn execution_lease_mid_write_and_pull_dispatch_laws() {
    struct BlockingTool {
        calls: AtomicUsize,
        first_entered: Arc<tokio::sync::Notify>,
        second_entered: Option<Arc<tokio::sync::Notify>>,
    }

    #[async_trait]
    impl crate::runner::ToolHandler for BlockingTool {
        async fn execute(&self, _call: &crate::events::ToolCall) -> Result<serde_json::Value> {
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            if idx == 0 {
                self.first_entered.notify_one();
            } else if let Some(second) = &self.second_entered {
                second.notify_one();
            }
            futures::future::pending().await
        }
    }

    let make_fc = |id: &str, name: &str| ServerEvent::FunctionCallDone {
        event_id: format!("e-{id}"),
        response_id: "r1".into(),
        item_id: "i1".into(),
        output_index: 0,
        call_id: id.into(),
        name: name.into(),
        arguments: serde_json::json!({}),
    };
    let model: Arc<dyn crate::model::RealtimeModel> = Arc::new(StubModel);

    // 1) Mid-write drop (LeasePhase::Computed): dropping settle while blocked in
    // invoke_write promotes InFlight to Answered(write) instead of stranding InFlight.
    let write_entered = Arc::new(tokio::sync::Notify::new());
    let mid_runner =
        crate::runner::RealtimeRunner::builder().model(Arc::clone(&model)).build().unwrap();
    mid_runner
        .set_initial_session(Arc::new(
            StubSession::new("s-mid").with_blocking_send_tool_response(Arc::clone(&write_entered)),
        ))
        .await
        .unwrap();
    let mid_gen = mid_runner.active_generation().await.unwrap();
    assert!(mid_runner.classify_polled_event(&mid_gen, make_fc("c_mid", "lookup")).is_some());
    let mid_lease = crate::runner::ExecutionLease::claim(&mid_gen.call_ledger, "c_mid");
    let mid_val = serde_json::json!({ "committed": "mid-write" });
    {
        let entered_fut = write_entered.notified();
        tokio::pin!(entered_fut);
        entered_fut.as_mut().enable();
        let settle_fut = crate::runner::ToolEvalOutcome::output(mid_val.clone()).settle(
            &mid_runner,
            "c_mid",
            mid_lease,
            None,
        );
        tokio::pin!(settle_fut);
        tokio::select! {
            _ = entered_fut => {}
            _ = &mut settle_fut => panic!("blocking send_tool_output_checked must not complete"),
        }
    }
    assert_eq!(
        mid_gen.call_ledger.lock().admit("c_mid"),
        CallAdmission::Reanswer(ToolWrite::output_only("c_mid", mid_val))
    );

    // 2) Pull-based next_event() + dispatch_tool_call():
    //    - retry-safe drop rolls back to Deliver;
    //    - non-idempotent post-start drop settles outcome_unknown;
    //    - concurrent second dispatch_tool_call cannot roll back the active owner.
    let read_entered = Arc::new(tokio::sync::Notify::new());
    let ni_entered = Arc::new(tokio::sync::Notify::new());
    let race_first = Arc::new(tokio::sync::Notify::new());
    let race_second = Arc::new(tokio::sync::Notify::new());
    let pull_runner = crate::runner::RealtimeRunner::builder()
        .model(model)
        .tool(
            crate::config::ToolDefinition::new("read_gate")
                .with_effect(adk_core::ToolEffect::ReadOnly),
            BlockingTool {
                calls: AtomicUsize::new(0),
                first_entered: Arc::clone(&read_entered),
                second_entered: None,
            },
        )
        .tool(
            crate::config::ToolDefinition::new("write_gate")
                .with_effect(adk_core::ToolEffect::NonIdempotent),
            BlockingTool {
                calls: AtomicUsize::new(0),
                first_entered: Arc::clone(&ni_entered),
                second_entered: None,
            },
        )
        .tool(
            crate::config::ToolDefinition::new("race_gate")
                .with_effect(adk_core::ToolEffect::ReadOnly),
            BlockingTool {
                calls: AtomicUsize::new(0),
                first_entered: Arc::clone(&race_first),
                second_entered: Some(Arc::clone(&race_second)),
            },
        )
        .build()
        .unwrap();
    pull_runner
        .set_initial_session(Arc::new(StubSession::new("s-pull").with_queued_events([
            make_fc("c_pre", "read_gate"),
            make_fc("c_ni", "write_gate"),
            make_fc("c_race", "race_gate"),
        ])))
        .await
        .unwrap();
    let pull_gen = pull_runner.active_generation().await.unwrap();

    let empty_args = serde_json::json!({});

    // 2a: Pre-effect retry-safe drop rolls back InFlight -> Deliver.
    assert!(matches!(
        pull_runner.next_event().await,
        Some(Ok(ServerEvent::FunctionCallDone { .. }))
    ));
    {
        let entered_fut = read_entered.notified();
        tokio::pin!(entered_fut);
        entered_fut.as_mut().enable();
        let dispatch_fut = pull_runner.dispatch_tool_call("c_pre", "read_gate", &empty_args);
        tokio::pin!(dispatch_fut);
        tokio::select! {
            _ = entered_fut => {}
            _ = &mut dispatch_fut => panic!("blocking read_gate must not complete"),
        }
    }
    assert!(matches!(
        pull_gen.call_ledger.lock().admit("c_pre"),
        CallAdmission::Deliver { claim_seq: Some(_) }
    ));

    // 2b: Non-idempotent post-start drop settles outcome_unknown.
    assert!(matches!(
        pull_runner.next_event().await,
        Some(Ok(ServerEvent::FunctionCallDone { .. }))
    ));
    {
        let entered_fut = ni_entered.notified();
        tokio::pin!(entered_fut);
        entered_fut.as_mut().enable();
        let dispatch_fut = pull_runner.dispatch_tool_call("c_ni", "write_gate", &empty_args);
        tokio::pin!(dispatch_fut);
        tokio::select! {
            _ = entered_fut => {}
            _ = &mut dispatch_fut => panic!("blocking write_gate must not complete"),
        }
    }
    assert!(matches!(
        pull_gen.call_ledger.lock().admit("c_ni"),
        CallAdmission::Reanswer(write) if adk_core::is_outcome_unknown(&write.response.output)
    ));

    // 2c: Concurrent unleased second dispatch_tool_call drop cannot release active owner.
    assert!(matches!(
        pull_runner.next_event().await,
        Some(Ok(ServerEvent::FunctionCallDone { .. }))
    ));
    {
        let f1_entered = race_first.notified();
        tokio::pin!(f1_entered);
        f1_entered.as_mut().enable();
        let fut1 = pull_runner.dispatch_tool_call("c_race", "race_gate", &empty_args);
        tokio::pin!(fut1);
        tokio::select! {
            _ = f1_entered => {}
            _ = &mut fut1 => panic!("first race_gate call must not complete"),
        }
        {
            let f2_entered = race_second.notified();
            tokio::pin!(f2_entered);
            f2_entered.as_mut().enable();
            let fut2 = pull_runner.dispatch_tool_call("c_race", "race_gate", &empty_args);
            tokio::pin!(fut2);
            tokio::select! {
                _ = f2_entered => {}
                _ = &mut fut2 => panic!("second race_gate call must not complete"),
            }
        }
        assert_eq!(pull_gen.call_ledger.lock().admit("c_race"), CallAdmission::Duplicate);
    }
    assert!(matches!(
        pull_gen.call_ledger.lock().admit("c_race"),
        CallAdmission::Deliver { claim_seq: Some(_) }
    ));
}

#[cfg(feature = "integration")]
#[tokio::test]
async fn deferred_provider_preserves_and_drops_execution_lease() {
    let make_fc = |id: &str| ServerEvent::FunctionCallDone {
        event_id: format!("e-{id}"),
        response_id: "r1".into(),
        item_id: "i1".into(),
        output_index: 0,
        call_id: id.into(),
        name: "echo".into(),
        arguments: serde_json::json!({}),
    };
    let model: Arc<dyn crate::model::RealtimeModel> = Arc::new(StubModel);
    let inner_runner = Arc::new(
        crate::runner::RealtimeRunner::builder()
            .model(model)
            .tool_fn(crate::config::ToolDefinition::new("echo"), |_| {
                Ok(serde_json::json!({ "ok": true }))
            })
            .build()
            .unwrap(),
    );
    let pending_slot: Arc<std::sync::OnceLock<std::sync::Weak<crate::integration::Inner>>> =
        Arc::new(std::sync::OnceLock::new());
    let injected = Arc::new(AtomicBool::new(false));
    let slot_cb = Arc::clone(&pending_slot);
    let injected_cb = Arc::clone(&injected);
    inner_runner
        .set_initial_session(Arc::new(
            StubSession::new("s-deferred")
                .with_queued_events([make_fc("c_def"), make_fc("c_def_drop")])
                .with_on_next_event(move || {
                    if !injected_cb.swap(true, Ordering::SeqCst)
                        && let Some(weak) = slot_cb.get()
                        && let Some(inner) = weak.upgrade()
                    {
                        inner.pending_events.lock().unwrap_or_else(|e| e.into_inner()).push_back(
                            crate::integration::PendingEvent::Synthetic(
                                ServerEvent::ToolConfirmationRequested {
                                    call_id: "hold-1".into(),
                                    request: adk_core::ToolConfirmationRequest::new(
                                        "approve",
                                        serde_json::json!({}),
                                    ),
                                },
                            ),
                        );
                    }
                }),
        ))
        .await
        .unwrap();
    let gen0 = inner_runner.active_generation().await.unwrap();
    let runner_keepalive = Arc::clone(&inner_runner);
    let inner = Arc::new(crate::integration::Inner {
        runner: inner_runner,
        session_service: None,
        memory_service: None,
        plugin_manager: None,
        aggregator: tokio::sync::RwLock::new(crate::integration::TranscriptAggregator::new()),
        identity: crate::integration::SessionIdentity {
            app_name: "app".into(),
            user_id: "user".into(),
            session_id: "sess".into(),
        },
        config: crate::integration::IntegrationConfig::default(),
        adk_tools: std::collections::HashMap::new(),
        request_context: None,
        pending_events: Default::default(),
        connected_calls: Default::default(),
        concurrent_dispatch: false,
        #[cfg(feature = "guardrails")]
        output_guardrails: None,
    });
    let _ = pending_slot.set(Arc::downgrade(&inner));
    let integrated = crate::integration::IntegratedRealtimeRunner::from_arc_inner(inner);

    // 1) First poll returns the preempting hold while keeping c_def leased (Duplicate).
    assert!(matches!(
        integrated.next_event().await,
        Some(Ok(ServerEvent::ToolConfirmationRequested { call_id, .. })) if call_id == "hold-1"
    ));
    assert_eq!(gen0.call_ledger.lock().admit("c_def"), CallAdmission::Duplicate);

    // 2) Second poll pops DeferredProvider(c_def), dispatches it with its lease, and settles.
    assert!(matches!(
        integrated.next_event().await,
        Some(Ok(ServerEvent::FunctionCallDone { call_id, .. })) if call_id == "c_def"
    ));
    assert_eq!(
        gen0.call_ledger.lock().admit("c_def"),
        CallAdmission::Reanswer(ToolWrite::output_only("c_def", serde_json::json!({ "ok": true })))
    );

    // 3) Dropping an IntegratedRealtimeRunner with a queued DeferredProvider rolls back its claim
    // even while the underlying RealtimeRunner (and its open EpochLedger) stays alive.
    injected.store(false, Ordering::SeqCst);
    assert!(matches!(
        integrated.next_event().await,
        Some(Ok(ServerEvent::ToolConfirmationRequested { call_id, .. })) if call_id == "hold-1"
    ));
    assert_eq!(gen0.call_ledger.lock().admit("c_def_drop"), CallAdmission::Duplicate);
    drop(integrated);
    assert!(!gen0.call_ledger.lock().is_sealed());
    assert!(matches!(
        gen0.call_ledger.lock().admit("c_def_drop"),
        CallAdmission::Deliver { claim_seq: Some(_) }
    ));
    drop(runner_keepalive);
}

#[tokio::test]
async fn liveness_watch_tracks_serving_recovering_graceful_closing_and_rollback() {
    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let unblock_notify = Arc::new(tokio::sync::Notify::new());
    let mock_rec = Arc::new(BarrierRecovery {
        entered_notify: Arc::clone(&entered_notify),
        unblock_notify: Arc::clone(&unblock_notify),
    });

    let initial_session = Arc::new(StubSession::new("gen-0").with_recovery(mock_rec));
    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(3).unwrap())
        .with_deadline(Duration::from_secs(5));
    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));

    let mut rx = supervisor.subscribe_liveness();
    assert_eq!(*rx.borrow(), crate::recovery::TransportLiveness::Healthy { generation: 0 });

    // Healthy(0) -> Recovering(0) -> Healthy(1)
    let sup_clone = Arc::clone(&supervisor);
    let handle = tokio::spawn(async move {
        let report = FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof };
        sup_clone.report_failure(report).await
    });
    entered_notify.notified().await;
    let state = *tokio::time::timeout(
        Duration::from_secs(2),
        rx.wait_for(|l| *l == crate::recovery::TransportLiveness::Recovering { generation: 0 }),
    )
    .await
    .expect("timed out waiting for Recovering(0)")
    .unwrap();
    assert_eq!(state, crate::recovery::TransportLiveness::Recovering { generation: 0 });
    unblock_notify.notify_one();
    let res = handle.await.unwrap();
    assert!(res.is_ok(), "report_failure should recover: {:?}", res);
    let state = *tokio::time::timeout(
        Duration::from_secs(2),
        rx.wait_for(|l| *l == crate::recovery::TransportLiveness::Healthy { generation: 1 }),
    )
    .await
    .expect("timed out waiting for Healthy(1)")
    .unwrap();
    assert_eq!(state, crate::recovery::TransportLiveness::Healthy { generation: 1 });

    // GracefulClosing rollback on Ok(false)
    let ok = supervisor.complete_silently().await.unwrap();
    assert!(!ok);
    assert_eq!(supervisor.status().await, TransportStatus::Healthy);
    assert_eq!(*rx.borrow(), crate::recovery::TransportLiveness::Healthy { generation: 1 });

    // Closed terminal
    supervisor.close().await.unwrap();
    let state = *tokio::time::timeout(
        Duration::from_secs(2),
        rx.wait_for(|l| *l == crate::recovery::TransportLiveness::Closed),
    )
    .await
    .expect("timed out waiting for Closed")
    .unwrap();
    assert_eq!(state, crate::recovery::TransportLiveness::Closed);
}

#[tokio::test]
async fn liveness_watch_marks_graceful_closing_then_closed() {
    let initial_session = Arc::new(StubSession::new("done").with_complete_ok());
    let policy = RecoveryPolicy::default();
    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));
    let mut rx = supervisor.subscribe_liveness();
    assert_eq!(*rx.borrow(), crate::recovery::TransportLiveness::Healthy { generation: 0 });

    let ok = supervisor.complete_silently().await.unwrap();
    assert!(ok);
    assert_eq!(supervisor.status().await, TransportStatus::GracefulClosing);
    assert_eq!(*rx.borrow(), crate::recovery::TransportLiveness::GracefulClosing { generation: 0 });

    let finalized = supervisor.finalize_graceful_end(0).await;
    assert!(finalized);
    let state = tokio::time::timeout(
        Duration::from_secs(2),
        rx.wait_for(|l| *l == crate::recovery::TransportLiveness::Closed),
    )
    .await
    .expect("timed out waiting for Closed")
    .unwrap();
    assert_eq!(*state, crate::recovery::TransportLiveness::Closed);
}

#[tokio::test]
async fn liveness_watch_marks_recovering_then_exhausted() {
    let initial_session = Arc::new(StubSession::new("gen-0"));
    let policy = RecoveryPolicy::default()
        .with_max_attempts(NonZeroU32::new(1).unwrap())
        .with_deadline(Duration::from_secs(1));
    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));
    let mut rx = supervisor.subscribe_liveness();
    assert_eq!(*rx.borrow(), crate::recovery::TransportLiveness::Healthy { generation: 0 });

    let res = supervisor
        .report_failure(FailureReport { generation: 0, cause: RecoveryCause::UnexpectedEof })
        .await;
    assert!(res.is_err());
    let state = tokio::time::timeout(
        Duration::from_secs(2),
        rx.wait_for(|l| *l == crate::recovery::TransportLiveness::Exhausted),
    )
    .await
    .expect("timed out waiting for Exhausted")
    .unwrap();
    assert_eq!(*state, crate::recovery::TransportLiveness::Exhausted);
}

#[tokio::test]
async fn liveness_watch_rolls_back_graceful_closing_on_cancel_drop() {
    let initial_session =
        Arc::new(StubSession::new("gen-hang").with_detach_behavior(DetachBehavior::Hang));
    let policy = RecoveryPolicy::default();
    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));
    let mut rx = supervisor.subscribe_liveness();
    assert_eq!(*rx.borrow(), crate::recovery::TransportLiveness::Healthy { generation: 0 });

    let sup_clone = Arc::clone(&supervisor);
    let task = tokio::spawn(async move { sup_clone.suspend_detached().await });

    let closing = *tokio::time::timeout(
        Duration::from_secs(2),
        rx.wait_for(|l| {
            *l == crate::recovery::TransportLiveness::GracefulClosing { generation: 0 }
        }),
    )
    .await
    .expect("timed out waiting for GracefulClosing(0)")
    .unwrap();
    assert_eq!(closing, crate::recovery::TransportLiveness::GracefulClosing { generation: 0 });

    task.abort();
    let _ = task.await;

    let restored = tokio::time::timeout(
        Duration::from_secs(2),
        rx.wait_for(|l| *l == crate::recovery::TransportLiveness::Healthy { generation: 0 }),
    )
    .await
    .expect("timed out waiting for Healthy(0) rollback after cancel drop")
    .unwrap();
    assert_eq!(*restored, crate::recovery::TransportLiveness::Healthy { generation: 0 });
}

#[tokio::test]
async fn liveness_watch_rolls_back_when_clear_now_cancelled_under_lock_contention() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let initial_session = Arc::new(
        StubSession::new("gen-0").with_complete_gate(Arc::clone(&entered), Arc::clone(&release)),
    );
    let policy = RecoveryPolicy::default();
    let config = Arc::new(tokio::sync::RwLock::new(crate::config::RealtimeConfig::default()));
    let supervisor =
        Arc::new(RecoverySupervisor::with_initial_session(policy, config, initial_session));
    let mut rx = supervisor.subscribe_liveness();
    assert_eq!(*rx.borrow(), crate::recovery::TransportLiveness::Healthy { generation: 0 });

    let sup_clone = Arc::clone(&supervisor);
    let task = tokio::spawn(async move { sup_clone.complete_silently().await });

    entered.notified().await;
    assert_eq!(*rx.borrow(), crate::recovery::TransportLiveness::GracefulClosing { generation: 0 });

    let read_guard = supervisor.core.read().await;
    release.notify_one();
    for _ in 0..32 {
        if supervisor.core.try_read().is_none() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        supervisor.core.try_read().is_none(),
        "expected task to park on contended CoreCell write lock inside clear_now"
    );

    task.abort();
    let _ = task.await;
    drop(read_guard);

    let restored = *tokio::time::timeout(
        Duration::from_secs(2),
        rx.wait_for(|l| *l == crate::recovery::TransportLiveness::Healthy { generation: 0 }),
    )
    .await
    .expect("timed out waiting for Healthy(0) rollback after clear_now cancel")
    .unwrap();
    assert_eq!(restored, crate::recovery::TransportLiveness::Healthy { generation: 0 });
    assert!(
        supervisor.admit_write().await.is_ok(),
        "GracefulEndPending must be cleared so writes are admitted"
    );
}
