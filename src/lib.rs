pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub mod agent;
pub mod config;
pub mod context_bundle;
pub mod context_result;
pub mod controller;
pub mod domain;
pub mod dsl;
pub mod engine;
pub mod event_ingress;
pub mod event_wait;
pub mod goal;
pub mod harness;
pub mod hash;
pub mod ingress;
pub mod mcp;
pub mod model;
pub mod policy;
pub mod protocol;
pub mod schema;
#[allow(deprecated)]
pub mod store;
pub mod task;
pub mod tools;

pub use agent::{
    AgentCommandId, AgentKernel, AgentLifecycleAction, AgentLifecycleAuthorizer,
    AgentPolicyDecision, AgentRuntimeError, BlockGoal, ClaimAgentCommand, CompleteAgentCommand,
    CompleteGoal, FailAgentCommand, FailTask, GoalCriterionProjection, GoalProjection,
    HarnessStructuralLimits, HarnessTool, InvokeHarness, KernelCommand, KernelCommandPayload,
    KiteAgentRuntime, KiteFrameId, KiteFrameSnapshot, KiteFrameState, KiteRuntimeState,
    RequestApproval, RequestContext, RuntimeCeilings, RuntimeCommandKey, RuntimeDisposition,
    RuntimeEvent, RuntimeHistoryItem, RuntimeHistoryKind, RuntimeStateSnapshot, RuntimeTransition,
    TaskOwnerAuthorizer, WaitForEvent, validate_transition,
};
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub use agent::{AgentRuntime, RuntimeHandle, RuntimeStart};
pub use config::{ConfigError, HarnessConfig, HarnessMode};
pub use context_bundle::{
    ContextArtifactContent, ContextArtifactContentLoader, ContextArtifactLoaderError,
    ContextBundle, ContextBundleArtifact, ContextBundleError, ContextBundleLimits,
    ContextBundleRequest, ContextTruncation, DenyContextArtifactContentLoader,
    MAX_CONTEXT_BUNDLE_INPUT_BYTES,
};
pub use context_result::{ContextResultDispatcher, ContextResultRecoveryReport};
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub use context_result::{ContextResultDispatcherTestFault, ContextResultDispatcherTestFaultPoint};
pub use controller::{
    AssignmentView, ConditionView, Controller, ObservationView, Phase, StartAssignment, Verdict,
};
pub use domain::{
    Capability, CatalogEpochId, FrameId, IdempotencyKey, PermissionRequestId, PolicyRevision,
    PrincipalId, RunId, Secret, SessionId, UserTaskId,
};
pub use dsl::ModelRole;
pub use engine::{
    AgentCommandDispatcher, AnswerQuestion, CancelRun, Engine, EngineConfig, EngineError,
    HarnessDispatcherError, HarnessExecutionError, HarnessExecutionResult, HarnessRecoveryReport,
    PermissionChoice, RecoveryReport, ResolvePermission, RetryRecovery,
};
#[cfg(feature = "test-support")]
pub use engine::{
    HarnessDispatcherTestBarrier, HarnessDispatcherTestBarrierPoint, HarnessDispatcherTestFault,
    HarnessDispatcherTestFaultPoint,
};
pub use event_ingress::{
    AcceptedSemanticEvent, ConnectorEventReceipt, EventIngressError, ReceiveConnectorEvent,
    RejectedSemanticEvent,
};
pub use event_wait::{EventWaitDispatcher, EventWaitRecoveryReport};
#[cfg(feature = "test-support")]
pub use event_wait::{
    EventWaitDispatcherTestBarrier, EventWaitDispatcherTestBarrierPoint,
    EventWaitDispatcherTestFault, EventWaitDispatcherTestFaultPoint,
};
pub use goal::{
    CriterionAssertion, EvidenceId, EvidenceRecord, EvidenceSourceIdentity, GoalBlocker,
    GoalContract, GoalContractError, GoalPhase, SuccessCriterion, goal_edge_allowed,
};
pub use harness::{
    BuiltinHarnessPlugin, DenyAllHarnessApprovals, HarnessApprovalBroker, HarnessEventEnvelope,
    HarnessEventSink, HarnessPlugin, HarnessRegistry, HarnessRequestEnvelope, HarnessTerminal,
    PostgresHarnessEventSink,
};
pub use hash::{HashError, canonical_json, canonical_sha256};
pub use ingress::{
    ChannelRole, ConnectorBinding, ConnectorConfiguration, ConnectorId, ConnectorLimits,
    ConnectorRole, ContextArtifactSubmission, ContextDefinition, ContextPluginUnavailable,
    ContextPluginWait, ContextRetrySchedule, ContextRole, EventDefinition, IngressError,
    RegisterConnectorConfiguration, RegisteredConnectorConfiguration, ResolveContext,
    ResolvedContextArtifact, TaskStart,
};
pub use mcp::{
    AuthenticatedMcpPeer, CatalogRefresh, McpError, McpLimits, McpManager, McpServerConfig,
    RemoteTool, RmcpPeer, closed_schema,
};
pub use model::{
    ModelClient, ModelError, ModelErrorKind, ModelRequest, ModelResponse, ModelResponseItemKind,
    ResponsesClient, ResponsesConfig,
};
#[cfg(feature = "test-support")]
pub use policy::TypedAuthorizer;
pub use policy::{
    CedarAuthorizer, OneOfPrimitive, PersistedAuthorizer, PolicyDecision, PolicyEffect,
    PolicyError, PolicyEvaluation, PolicyGeneration, PolicyRequest, PolicyRule, PolicyTarget,
    Primitive, SessionAuthorizer, SessionPolicy,
};
#[cfg(feature = "acp-v2")]
pub use protocol::V2Adapter;
pub use protocol::{
    AGENT_RUNTIME_UNAVAILABLE, AgentEventCursor, Application, ApplicationCommand,
    ApplicationContext, ApplicationResult, ApplicationSession, AuthenticatedConnection,
    CloseSession, EventCursor, GetAgentExecution, GetAssignment, GetRun, GetUserTask,
    NegotiatedProtocol, NewSession, PermissionResponseContext, ProtocolAdapter, ProtocolConnection,
    ProtocolError, ProtocolNegotiation, PublishDefinition, ResumeSession,
    StaticBearerAuthenticator, TransportKind, UpdateSessionPolicy, V1Adapter, serve_ndjson,
};
pub use schema::{ClosedSchema, PrimitiveValue, SchemaError};
pub use store::{
    AcceptedUserTask, AgentCommandContext, AgentCommandState, AgentCommandView,
    AgentRecoveryReport, AgentStartCommit, AgentStartSeed, AgentTaskEvent, AgentTaskEventKind,
    Bindings, CreateSession, FrameCommand, ModelAttempt, NewChild, NewPermissionRequest,
    PendingPermission, PolicyUpdate, PostgresStore, PublishedDefinition, Question,
    RecoverableToolCall, RunEvent, RunState, RunToolBinding, RunView, RunnableFrame, SessionView,
    StartRun, StoreError, StoreLimits, SuspensionFrame, ToolCallIntent,
};
pub use task::{
    AgentExecutionView, AgentSelector, CancelUserTask, HarnessRole, OperationalStatus,
    PauseUserTask, ResumeUserTask, StartAgent, SubmitUserTask, TaskLifecycle, TaskPreferences,
    TaskTarget, UserTaskError,
};
pub use tools::{
    BoundTool, CatalogTool, EffectKind, InProcessToolRegistry, RecoverySupport, ToolCall,
    ToolCatalogSnapshot, ToolError, ToolFailure, ToolResolver, ToolStatus, TrustedTool,
    ValidatedArguments, bind_tool,
};
