use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use kiteframe::harness::{
    DenyAllHarnessApprovals, HarnessAcceptanceBarrier, HarnessApprovalBroker,
    HarnessApprovalDecision, HarnessApprovalRequest, HarnessCapabilities, HarnessCapability,
    HarnessEventEnvelope, HarnessEventSender, HarnessEventSink, HarnessFailure,
    HarnessInvocationEvent, HarnessInvocationId, HarnessInvocationOutput, HarnessInvocationRequest,
    HarnessPlugin, HarnessProfile, HarnessProfileId, HarnessRegistry, HarnessRequestEnvelope,
    HarnessTerminal, HarnessTransport, PostgresHarnessEventSink, emit_and_wait,
};
use kiteframe::store::HarnessInvocationEventRecord;
use kiteframe::{
    AgentCommandId, ClosedSchema, GoalProjection, HarnessStructuralLimits, InvokeHarness,
    PostgresStore,
};
use kiteframe_dsl::ModelRole;
use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn profile() -> HarnessProfile {
    HarnessProfile {
        id: HarnessProfileId::new("test-harness-v1").unwrap(),
        transport: HarnessTransport::Builtin,
        source_repository: "https://example.test/harness".to_owned(),
        source_revision: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        program: "test-harness".to_owned(),
        args: vec![],
        required: BTreeSet::from([
            HarnessCapability::FreshSession,
            HarnessCapability::TextPrompt,
            HarnessCapability::PermissionOnce,
            HarnessCapability::Cancel,
            HarnessCapability::CommittedOutput,
        ]),
        optional: BTreeSet::new(),
        fresh_sessions_only: true,
    }
}

fn request() -> HarnessInvocationRequest {
    HarnessInvocationRequest {
        invocation_id: HarnessInvocationId::new(Uuid::now_v7()),
        command_id: AgentCommandId::new(Uuid::now_v7()),
        command_revision: 0,
        profile_id: profile().id,
        workspace: "/workspace".into(),
        payload: InvokeHarness {
            role: ModelRole::Reasoning,
            prompt: "test".to_owned(),
            goal: GoalProjection {
                objective: "test".to_owned(),
                success: vec![],
                constraints: vec![],
                blocked_when: vec![],
            },
            input: json!({}),
            input_schema: ClosedSchema::object("input", Default::default()),
            result_schema: ClosedSchema::object("result", Default::default()),
            tools: vec![],
            projected_history: vec![],
            limits: HarnessStructuralLimits {
                model_turns_remaining: 1,
                tool_calls_per_response: 1,
                response_item_bytes: 1024,
                active_execution_millis_remaining: 1000,
            },
        },
        payload_digest: "sha256:payload".to_owned(),
    }
}

#[derive(Default)]
struct RecordingHarnessEventSink(Mutex<Vec<HarnessEventEnvelope>>);

struct AppendOnlyHarnessEventSink;

struct TestAcceptanceBarrier;

#[async_trait]
impl HarnessAcceptanceBarrier for TestAcceptanceBarrier {
    async fn commit(&self) -> Result<(), HarnessFailure> {
        Ok(())
    }
}

#[async_trait]
trait HarnessRegistryTestExt {
    async fn invoke_with_test_barrier(
        &self,
        request: HarnessInvocationRequest,
        approvals: Arc<dyn HarnessApprovalBroker>,
        sink: Arc<dyn HarnessEventSink>,
    ) -> HarnessTerminal;
}

#[async_trait]
impl HarnessRegistryTestExt for HarnessRegistry {
    async fn invoke_with_test_barrier(
        &self,
        request: HarnessInvocationRequest,
        approvals: Arc<dyn HarnessApprovalBroker>,
        sink: Arc<dyn HarnessEventSink>,
    ) -> HarnessTerminal {
        self.invoke_with_acceptance_barrier(
            request,
            approvals,
            sink,
            Arc::new(TestAcceptanceBarrier),
        )
        .await
    }
}

#[async_trait]
impl HarnessEventSink for AppendOnlyHarnessEventSink {
    async fn append(&self, _event: HarnessEventEnvelope) -> Result<(), HarnessFailure> {
        Ok(())
    }
}

#[test]
fn frozen_event_sink_is_append_only_and_postgres_constructor_takes_only_the_store() {
    let _sink: Arc<dyn HarnessEventSink> = Arc::new(AppendOnlyHarnessEventSink);
    let _constructor: fn(Arc<PostgresStore>) -> PostgresHarnessEventSink =
        PostgresHarnessEventSink::new;
}

impl RecordingHarnessEventSink {
    fn sequences(&self) -> Vec<u64> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|event| event.sequence)
            .collect()
    }
}

#[async_trait]
impl HarnessEventSink for RecordingHarnessEventSink {
    async fn append(&self, event: HarnessEventEnvelope) -> Result<(), HarnessFailure> {
        self.0.lock().unwrap().push(event);
        Ok(())
    }
}

struct FailingHarnessEventSink;

#[async_trait]
impl HarnessEventSink for FailingHarnessEventSink {
    async fn append(&self, _event: HarnessEventEnvelope) -> Result<(), HarnessFailure> {
        Err(HarnessFailure::new(
            "harness_event_persistence_failed",
            "test sink is unavailable",
        ))
    }
}

struct FailAfterOneHarnessEventSink(Mutex<usize>);

#[async_trait]
impl HarnessEventSink for FailAfterOneHarnessEventSink {
    async fn append(&self, _event: HarnessEventEnvelope) -> Result<(), HarnessFailure> {
        let mut calls = self.0.lock().unwrap();
        *calls += 1;
        if *calls == 1 {
            Ok(())
        } else {
            Err(HarnessFailure::new(
                "harness_event_persistence_failed",
                "test sink failed after the first append",
            ))
        }
    }
}

enum FakeMode {
    Events(Vec<HarnessInvocationEvent>),
    WaitForCancel,
    Retryable(HarnessFailure),
    RetryableAfterAcceptance(HarnessFailure),
    Failed(HarnessFailure),
    OutcomeUnknown(HarnessFailure),
}

struct FakePlugin {
    profile: HarnessProfile,
    protocol_version: u16,
    describe_failure: Option<HarnessFailure>,
    mode: FakeMode,
}

struct BurstPlugin {
    profile: HarnessProfile,
    reports: mpsc::UnboundedSender<Result<(), HarnessFailure>>,
}

struct LateEmitterPlugin {
    profile: HarnessProfile,
    release: Arc<tokio::sync::Notify>,
    reports: mpsc::UnboundedSender<Result<(), HarnessFailure>>,
}

impl LateEmitterPlugin {
    fn new() -> (
        Arc<Self>,
        Arc<tokio::sync::Notify>,
        mpsc::UnboundedReceiver<Result<(), HarnessFailure>>,
    ) {
        let release = Arc::new(tokio::sync::Notify::new());
        let (reports, receiver) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                profile: profile(),
                release: release.clone(),
                reports,
            }),
            release,
            receiver,
        )
    }
}

impl BurstPlugin {
    fn new() -> (
        Arc<Self>,
        mpsc::UnboundedReceiver<Result<(), HarnessFailure>>,
    ) {
        let (reports, receiver) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                profile: profile(),
                reports,
            }),
            receiver,
        )
    }
}

impl FakePlugin {
    fn with_protocol_version(protocol_version: u16) -> Self {
        Self {
            profile: profile(),
            protocol_version,
            describe_failure: None,
            mode: FakeMode::Events(vec![]),
        }
    }

    fn events_then_success(events: Vec<HarnessInvocationEvent>) -> Self {
        Self {
            profile: profile(),
            protocol_version: 1,
            describe_failure: None,
            mode: FakeMode::Events(events),
        }
    }

    fn wait_for_cancel() -> Self {
        Self {
            profile: profile(),
            protocol_version: 1,
            describe_failure: None,
            mode: FakeMode::WaitForCancel,
        }
    }

    fn with_describe_failure(code: &'static str) -> Self {
        Self {
            profile: profile(),
            protocol_version: 1,
            describe_failure: Some(HarnessFailure::new(code, "plugin handshake detail")),
            mode: FakeMode::Events(vec![]),
        }
    }

    fn with_terminal(mode: FakeMode) -> Self {
        Self {
            profile: profile(),
            protocol_version: 1,
            describe_failure: None,
            mode,
        }
    }
}

#[async_trait]
impl HarnessPlugin for FakePlugin {
    fn profile(&self) -> &HarnessProfile {
        &self.profile
    }

    async fn describe_capabilities(&self) -> Result<HarnessCapabilities, HarnessFailure> {
        if let Some(error) = &self.describe_failure {
            return Err(error.clone());
        }
        Ok(HarnessCapabilities {
            protocol_version: self.protocol_version,
            implementation_name: "fake".to_owned(),
            implementation_version: "test".to_owned(),
            supported: self.profile.required.clone(),
        })
    }

    async fn start_invocation(
        &self,
        _request: HarnessRequestEnvelope,
        events: HarnessEventSender,
        _approvals: Arc<dyn HarnessApprovalBroker>,
        cancellation: CancellationToken,
    ) -> HarnessTerminal {
        match &self.mode {
            FakeMode::Events(events_to_emit) => {
                for event in events_to_emit.clone() {
                    if let Err(error) = emit_and_wait(&events, event).await {
                        return HarnessTerminal::OutcomeUnknown(error);
                    }
                }
                if let Err(error) = events.commit_acceptance().await {
                    return HarnessTerminal::OutcomeUnknown(error);
                }
                HarnessTerminal::Completed(HarnessInvocationOutput {
                    outcome: "ok".to_owned(),
                    fields: json!({}),
                    history: vec![],
                })
            }
            FakeMode::WaitForCancel => {
                cancellation.cancelled().await;
                HarnessTerminal::Cancelled
            }
            FakeMode::Retryable(error) => HarnessTerminal::Retryable(error.clone()),
            FakeMode::RetryableAfterAcceptance(error) => {
                emit_and_wait(&events, HarnessInvocationEvent::Started)
                    .await
                    .unwrap();
                events.commit_acceptance().await.unwrap();
                HarnessTerminal::Retryable(error.clone())
            }
            FakeMode::Failed(error) => HarnessTerminal::Failed(error.clone()),
            FakeMode::OutcomeUnknown(error) => HarnessTerminal::OutcomeUnknown(error.clone()),
        }
    }
}

#[async_trait]
impl HarnessPlugin for BurstPlugin {
    fn profile(&self) -> &HarnessProfile {
        &self.profile
    }

    async fn describe_capabilities(&self) -> Result<HarnessCapabilities, HarnessFailure> {
        Ok(HarnessCapabilities {
            protocol_version: 1,
            implementation_name: "burst".to_owned(),
            implementation_version: "test".to_owned(),
            supported: self.profile.required.clone(),
        })
    }

    async fn start_invocation(
        &self,
        _request: HarnessRequestEnvelope,
        events: HarnessEventSender,
        _approvals: Arc<dyn HarnessApprovalBroker>,
        _cancellation: CancellationToken,
    ) -> HarnessTerminal {
        let mut acknowledgements = Vec::new();
        for event in [
            HarnessInvocationEvent::Started,
            HarnessInvocationEvent::Progress {
                message: "second".to_owned(),
            },
            HarnessInvocationEvent::Progress {
                message: "third".to_owned(),
            },
        ] {
            let (persisted, acknowledgement) = oneshot::channel();
            events
                .send(kiteframe::harness::HarnessPendingEvent { event, persisted })
                .await
                .unwrap();
            acknowledgements.push(acknowledgement);
        }
        let reports = self.reports.clone();
        tokio::spawn(async move {
            for acknowledgement in acknowledgements {
                let result = acknowledgement.await.unwrap_or_else(|_| {
                    Err(HarnessFailure::new(
                        "harness_event_persistence_failed",
                        "event acknowledgement was dropped",
                    ))
                });
                let _ = reports.send(result);
            }
        });
        if let Err(error) = events.commit_acceptance().await {
            return HarnessTerminal::OutcomeUnknown(error);
        }
        HarnessTerminal::Completed(HarnessInvocationOutput {
            outcome: "ok".to_owned(),
            fields: json!({}),
            history: vec![],
        })
    }
}

#[async_trait]
impl HarnessPlugin for LateEmitterPlugin {
    fn profile(&self) -> &HarnessProfile {
        &self.profile
    }

    async fn describe_capabilities(&self) -> Result<HarnessCapabilities, HarnessFailure> {
        Ok(HarnessCapabilities {
            protocol_version: 1,
            implementation_name: "late-emitter".to_owned(),
            implementation_version: "test".to_owned(),
            supported: self.profile.required.clone(),
        })
    }

    async fn start_invocation(
        &self,
        _request: HarnessRequestEnvelope,
        events: HarnessEventSender,
        _approvals: Arc<dyn HarnessApprovalBroker>,
        _cancellation: CancellationToken,
    ) -> HarnessTerminal {
        emit_and_wait(&events, HarnessInvocationEvent::Started)
            .await
            .unwrap();
        if let Err(error) = events.commit_acceptance().await {
            return HarnessTerminal::OutcomeUnknown(error);
        }
        let release = self.release.clone();
        let reports = self.reports.clone();
        tokio::spawn(async move {
            release.notified().await;
            let _ = reports.send(
                emit_and_wait(
                    &events,
                    HarnessInvocationEvent::Progress {
                        message: "late".to_owned(),
                    },
                )
                .await,
            );
        });
        HarnessTerminal::Completed(HarnessInvocationOutput {
            outcome: "ok".to_owned(),
            fields: json!({}),
            history: vec![],
        })
    }
}

async fn registry_with(plugin: Arc<dyn HarnessPlugin>) -> HarnessRegistry {
    let mut registry = HarnessRegistry::new();
    registry.register(plugin).await.unwrap();
    registry
}

#[tokio::test]
async fn registry_rejects_capability_or_protocol_drift_before_invocation() {
    let plugin = Arc::new(FakePlugin::with_protocol_version(2));
    let mut registry = HarnessRegistry::new();
    let error = registry.register(plugin).await.unwrap_err();
    assert_eq!(error.code, "harness_protocol_incompatible");
    assert_eq!(registry.active_count(), 0);
}

#[tokio::test]
async fn registration_replay_requires_the_identical_profile_digest() {
    let mut registry = HarnessRegistry::new();
    registry
        .register(Arc::new(FakePlugin::events_then_success(vec![])))
        .await
        .unwrap();
    registry
        .register(Arc::new(FakePlugin::events_then_success(vec![])))
        .await
        .unwrap();

    let mut drifted = FakePlugin::events_then_success(vec![]);
    drifted.profile.program = "other-harness".to_owned();
    let error = registry.register(Arc::new(drifted)).await.unwrap_err();
    assert_eq!(error.code, "harness_protocol_incompatible");
}

#[tokio::test]
async fn cancel_targets_only_the_exact_active_invocation() {
    let plugin = Arc::new(FakePlugin::wait_for_cancel());
    let registry = registry_with(plugin).await;
    let invocation = request();
    let invocation_id = invocation.invocation_id.clone();
    let sink = Arc::new(RecordingHarnessEventSink::default());
    let task = tokio::spawn({
        let registry = registry.clone();
        async move {
            registry
                .invoke_with_test_barrier(invocation, Arc::new(DenyAllHarnessApprovals), sink)
                .await
        }
    });
    tokio::task::yield_now().await;
    assert!(registry.cancel(&invocation_id).await);
    assert_eq!(task.await.unwrap(), HarnessTerminal::Cancelled);
    assert!(
        !registry
            .cancel(&HarnessInvocationId::new(Uuid::now_v7()))
            .await
    );
}

#[tokio::test]
async fn registry_drains_and_sequences_events_before_returning_terminal() {
    let plugin = Arc::new(FakePlugin::events_then_success(vec![
        HarnessInvocationEvent::Started,
        HarnessInvocationEvent::Progress {
            message: "working".to_owned(),
        },
        HarnessInvocationEvent::AssistantMessage {
            text: "committed".to_owned(),
        },
    ]));
    let sink = Arc::new(RecordingHarnessEventSink::default());
    let terminal = registry_with(plugin)
        .await
        .invoke_with_test_barrier(request(), Arc::new(DenyAllHarnessApprovals), sink.clone())
        .await;
    assert!(matches!(terminal, HarnessTerminal::Completed(_)));
    assert_eq!(sink.sequences(), vec![0, 1, 2]);
}

#[test]
fn versioned_envelopes_reject_drift_and_preserve_the_canonical_digest() {
    let request_envelope = HarnessRequestEnvelope::new(request());
    let mut request_json = serde_json::to_value(request_envelope).unwrap();
    request_json["protocolVersion"] = json!(2);
    assert!(serde_json::from_value::<HarnessRequestEnvelope>(request_json).is_err());

    let invocation_id = HarnessInvocationId::new(Uuid::now_v7());
    let event =
        HarnessEventEnvelope::new(invocation_id.clone(), 0, HarnessInvocationEvent::Started);
    let mut event_json = serde_json::to_value(&event).unwrap();
    assert_eq!(
        serde_json::from_value::<HarnessEventEnvelope>(event_json.clone())
            .unwrap()
            .event_digest,
        event.event_digest
    );
    event_json["invocationId"] = json!(Uuid::now_v7());
    assert!(serde_json::from_value::<HarnessEventEnvelope>(event_json).is_err());

    let invalid_sequence =
        HarnessEventEnvelope::new(invocation_id, 1, HarnessInvocationEvent::Started);
    assert!(
        serde_json::from_value::<HarnessEventEnvelope>(
            serde_json::to_value(invalid_sequence).unwrap()
        )
        .is_err()
    );
}

#[test]
fn v1_approval_event_wire_fields_are_camel_case_and_closed() {
    let event = HarnessInvocationEvent::ApprovalRequested {
        request_id: "permission-7".to_owned(),
        title: "Need permission".to_owned(),
    };
    assert_eq!(
        serde_json::to_value(event).unwrap(),
        json!({
            "type": "approval_requested",
            "requestId": "permission-7",
            "title": "Need permission",
        })
    );
}

#[tokio::test]
async fn sink_failure_after_the_plugin_starts_is_outcome_unknown() {
    let plugin = Arc::new(FakePlugin::events_then_success(vec![
        HarnessInvocationEvent::Started,
    ]));
    let terminal = registry_with(plugin)
        .await
        .invoke_with_test_barrier(
            request(),
            Arc::new(DenyAllHarnessApprovals),
            Arc::new(FailingHarnessEventSink),
        )
        .await;
    assert!(matches!(terminal, HarnessTerminal::OutcomeUnknown(_)));
}

#[tokio::test]
async fn default_approval_broker_rejects_every_request() {
    let decision = DenyAllHarnessApprovals
        .decide(HarnessApprovalRequest {
            invocation_id: HarnessInvocationId::new(Uuid::now_v7()),
            request_id: "approval-1".to_owned(),
            title: "Need access".to_owned(),
        })
        .await;
    assert_eq!(decision, HarnessApprovalDecision::RejectOnce);
}

#[tokio::test]
async fn duplicate_active_invocation_is_rejected_without_replacing_cancellation_ownership() {
    let registry = registry_with(Arc::new(FakePlugin::wait_for_cancel())).await;
    let invocation = request();
    let invocation_id = invocation.invocation_id.clone();
    let first = tokio::spawn({
        let registry = registry.clone();
        async move {
            registry
                .invoke_with_test_barrier(
                    invocation,
                    Arc::new(DenyAllHarnessApprovals),
                    Arc::new(RecordingHarnessEventSink::default()),
                )
                .await
        }
    });
    tokio::task::yield_now().await;
    let duplicate = tokio::time::timeout(
        Duration::from_millis(100),
        registry.invoke_with_test_barrier(
            HarnessInvocationRequest {
                invocation_id: invocation_id.clone(),
                ..request()
            },
            Arc::new(DenyAllHarnessApprovals),
            Arc::new(RecordingHarnessEventSink::default()),
        ),
    )
    .await;
    assert!(matches!(
        duplicate,
        Ok(HarnessTerminal::Failed(HarnessFailure {
            code: "harness_failed",
            ..
        }))
    ));
    assert!(registry.cancel(&invocation_id).await);
    assert_eq!(first.await.unwrap(), HarnessTerminal::Cancelled);
}

#[tokio::test]
async fn aborting_an_invocation_removes_its_exact_active_entry() {
    let registry = registry_with(Arc::new(FakePlugin::wait_for_cancel())).await;
    let task = tokio::spawn({
        let registry = registry.clone();
        async move {
            registry
                .invoke_with_test_barrier(
                    request(),
                    Arc::new(DenyAllHarnessApprovals),
                    Arc::new(RecordingHarnessEventSink::default()),
                )
                .await
        }
    });
    tokio::task::yield_now().await;
    assert_eq!(registry.active_count(), 1);
    task.abort();
    let _ = task.await;
    assert_eq!(registry.active_count(), 0);
}

#[tokio::test]
async fn completed_plugin_without_started_event_fails_closed() {
    let terminal = registry_with(Arc::new(FakePlugin::events_then_success(vec![])))
        .await
        .invoke_with_test_barrier(
            request(),
            Arc::new(DenyAllHarnessApprovals),
            Arc::new(RecordingHarnessEventSink::default()),
        )
        .await;
    assert!(matches!(
        terminal,
        HarnessTerminal::Failed(HarnessFailure {
            code: "harness_protocol_incompatible",
            ..
        })
    ));
}

#[tokio::test]
async fn sink_failure_acknowledges_every_accepted_pending_event() {
    let (plugin, mut reports) = BurstPlugin::new();
    let terminal = registry_with(plugin)
        .await
        .invoke_with_test_barrier(
            request(),
            Arc::new(DenyAllHarnessApprovals),
            Arc::new(FailAfterOneHarnessEventSink(Mutex::new(0))),
        )
        .await;
    assert!(matches!(terminal, HarnessTerminal::OutcomeUnknown(_)));
    let acknowledgements = tokio::time::timeout(Duration::from_millis(100), async {
        vec![
            reports.recv().await.unwrap(),
            reports.recv().await.unwrap(),
            reports.recv().await.unwrap(),
        ]
    })
    .await
    .expect("every accepted event receives an acknowledgement");
    assert!(acknowledgements[0].is_ok());
    for acknowledgement in acknowledgements.iter().skip(1) {
        assert!(matches!(
            acknowledgement,
            Err(HarnessFailure {
                code: "harness_outcome_unknown",
                ..
            })
        ));
    }
}

#[tokio::test]
async fn cloned_sender_cannot_admit_events_after_terminal_drain() {
    let (plugin, release, mut reports) = LateEmitterPlugin::new();
    let sink = Arc::new(RecordingHarnessEventSink::default());
    let terminal = registry_with(plugin)
        .await
        .invoke_with_test_barrier(request(), Arc::new(DenyAllHarnessApprovals), sink.clone())
        .await;
    assert!(matches!(terminal, HarnessTerminal::Completed(_)));
    release.notify_one();
    let report = tokio::time::timeout(Duration::from_millis(100), reports.recv())
        .await
        .expect("late sender reports its rejected emission")
        .unwrap();
    assert!(matches!(
        report,
        Err(HarnessFailure {
            code: "harness_protocol_incompatible",
            ..
        })
    ));
    assert_eq!(sink.sequences(), vec![0]);
}

#[test]
fn journal_record_preserves_the_validated_envelope_digest() {
    let envelope = HarnessEventEnvelope::new(
        HarnessInvocationId::new(Uuid::now_v7()),
        0,
        HarnessInvocationEvent::Started,
    );
    let record = HarnessInvocationEventRecord::new(
        envelope.invocation_id.clone(),
        envelope.sequence,
        envelope.event.clone(),
    )
    .unwrap();
    assert_eq!(record.event_digest, envelope.event_digest);
    assert!(record.validate_digest().is_ok());
}

#[test]
fn event_only_digest_is_rejected_even_when_the_event_content_is_identical() {
    let invocation_id = HarnessInvocationId::new(Uuid::now_v7());
    let mut record = HarnessInvocationEventRecord::new(
        invocation_id.clone(),
        0,
        HarnessInvocationEvent::Started,
    )
    .unwrap();
    record.event_digest = kiteframe::canonical_sha256(&record.event).unwrap();
    assert!(record.validate_digest().is_err());
}

#[tokio::test]
async fn retryable_failure_is_retryable_before_acceptance_and_uncertain_after_acceptance() {
    let before = registry_with(Arc::new(FakePlugin::with_terminal(FakeMode::Retryable(
        HarnessFailure::new("harness_failed", "workspace was unavailable"),
    ))))
    .await
    .invoke_with_test_barrier(
        request(),
        Arc::new(DenyAllHarnessApprovals),
        Arc::new(RecordingHarnessEventSink::default()),
    )
    .await;
    assert!(matches!(before, HarnessTerminal::Retryable(_)));

    let after = registry_with(Arc::new(FakePlugin::with_terminal(
        FakeMode::RetryableAfterAcceptance(HarnessFailure::new(
            "harness_failed",
            "transport failed after model dispatch",
        )),
    )))
    .await
    .invoke_with_test_barrier(
        request(),
        Arc::new(DenyAllHarnessApprovals),
        Arc::new(RecordingHarnessEventSink::default()),
    )
    .await;
    assert!(matches!(
        after,
        HarnessTerminal::OutcomeUnknown(HarnessFailure {
            code: "harness_outcome_unknown",
            ..
        })
    ));
}

#[tokio::test]
async fn surfaced_harness_failure_codes_are_closed() {
    let allowed = [
        "harness_profile_unavailable",
        "harness_protocol_incompatible",
        "harness_capability_unsupported",
        "harness_permission_rejected",
        "harness_cancelled",
        "harness_failed",
        "harness_outcome_unknown",
    ];
    let registry = registry_with(Arc::new(FakePlugin::wait_for_cancel())).await;
    let invocation = request();
    let invocation_id = invocation.invocation_id.clone();
    let active = tokio::spawn({
        let registry = registry.clone();
        async move {
            registry
                .invoke_with_test_barrier(
                    invocation,
                    Arc::new(DenyAllHarnessApprovals),
                    Arc::new(RecordingHarnessEventSink::default()),
                )
                .await
        }
    });
    tokio::task::yield_now().await;
    let duplicate = registry
        .invoke_with_test_barrier(
            HarnessInvocationRequest {
                invocation_id: invocation_id.clone(),
                ..request()
            },
            Arc::new(DenyAllHarnessApprovals),
            Arc::new(RecordingHarnessEventSink::default()),
        )
        .await;
    let HarnessTerminal::Failed(duplicate_error) = duplicate else {
        panic!("duplicate invocation must fail")
    };
    assert!(allowed.contains(&duplicate_error.code));
    assert!(registry.cancel(&invocation_id).await);
    let _ = active.await;

    let sink_failure = registry_with(Arc::new(FakePlugin::events_then_success(vec![
        HarnessInvocationEvent::Started,
    ])))
    .await
    .invoke_with_test_barrier(
        request(),
        Arc::new(DenyAllHarnessApprovals),
        Arc::new(FailingHarnessEventSink),
    )
    .await;
    let HarnessTerminal::OutcomeUnknown(sink_error) = sink_failure else {
        panic!("sink failure must be outcome unknown")
    };
    assert!(allowed.contains(&sink_error.code));
}

#[tokio::test]
async fn plugin_originated_failure_codes_are_normalized_at_registry_boundaries() {
    let mut registry = HarnessRegistry::new();
    let registration_error = registry
        .register(Arc::new(FakePlugin::with_describe_failure(
            "plugin_custom_error",
        )))
        .await
        .unwrap_err();
    assert_eq!(registration_error.code, "harness_failed");
    assert_eq!(registration_error.detail, "plugin handshake detail");

    for (mode, expected_code) in [
        (
            FakeMode::Retryable(HarnessFailure::new("plugin_custom_error", "retry detail")),
            "harness_failed",
        ),
        (
            FakeMode::Failed(HarnessFailure::new("plugin_custom_error", "failed detail")),
            "harness_failed",
        ),
        (
            FakeMode::OutcomeUnknown(HarnessFailure::new(
                "plugin_custom_error",
                "uncertain detail",
            )),
            "harness_outcome_unknown",
        ),
    ] {
        let terminal = registry_with(Arc::new(FakePlugin::with_terminal(mode)))
            .await
            .invoke_with_test_barrier(
                request(),
                Arc::new(DenyAllHarnessApprovals),
                Arc::new(RecordingHarnessEventSink::default()),
            )
            .await;
        let failure = match terminal {
            HarnessTerminal::Retryable(error)
            | HarnessTerminal::Failed(error)
            | HarnessTerminal::OutcomeUnknown(error) => error,
            _ => panic!("plugin terminal failure must remain a terminal failure"),
        };
        assert_eq!(failure.code, expected_code);
    }
}
