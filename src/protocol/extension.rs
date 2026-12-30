use serde::Deserialize;
use serde_json::Value;

use crate::dsl::DefinitionKind;
use crate::{
    AnswerQuestion, CancelRun, IdempotencyKey, ListAssignments, Phase, PolicyRevision,
    RetryRecovery, RunId, SessionId, SessionPolicy, StartRun, UserTaskId,
};

use super::{
    AgentEventCursor, ApplicationCommand, EventCursor, GetAgentExecution, GetAssignment, GetRun,
    GetUserTask, ProtocolError, PublishDefinition, StopAssignment, UpdateSessionPolicy,
    decode_connector_event, decode_connector_registration, decode_context_plugin_unavailable,
    decode_context_resolution,
};

pub(super) fn decode_extension(
    method: &str,
    params: Value,
) -> Result<ApplicationCommand, ProtocolError> {
    match method {
        "_kiteframe/workflow/publish" => {
            decode(params).map(|dto: PublishDto| dto.into_command(Some(DefinitionKind::Workflow)))
        }
        "_kiteframe/definition/publish" => {
            decode(params).map(|dto: PublishDto| dto.into_command(None))
        }
        "_kiteframe/task/submit" => decode(params).map(ApplicationCommand::SubmitTask),
        "_kiteframe/task/get" => decode(params).map(GetTaskDto::into_command),
        "_kiteframe/agent/start" => decode(params).map(ApplicationCommand::StartAgent),
        "_kiteframe/agent/get" => decode(params).map(GetAgentExecutionDto::into_command),
        "_kiteframe/task/pause" => decode(params).map(ApplicationCommand::PauseTask),
        "_kiteframe/task/resume" => decode(params).map(ApplicationCommand::ResumeTask),
        "_kiteframe/task/cancel" => decode(params).map(ApplicationCommand::CancelTask),
        "_kiteframe/task/events" => decode(params).map(AgentEventCursorDto::into_command),
        "_kiteframe/assignment/start" => decode(params).map(ApplicationCommand::StartAssignment),
        "_kiteframe/assignment/get" => decode(params).map(GetAssignmentDto::into_command),
        "_kiteframe/assignment/list" => decode(params).map(ListAssignmentsDto::into_command),
        "_kiteframe/assignment/stop" => decode(params).map(StopAssignmentDto::into_command),
        "_kiteframe/run/start" => decode(params).map(StartDto::into_command),
        "_kiteframe/run/get" => decode(params).map(GetDto::into_command),
        "_kiteframe/run/answer" => decode(params).map(AnswerDto::into_command),
        "_kiteframe/run/cancel" => decode(params).map(CancelDto::into_command),
        "_kiteframe/run/recovery/retry" => decode(params).map(RetryRecoveryDto::into_command),
        "_kiteframe/session/policy/update" => decode(params).map(UpdatePolicyDto::into_command),
        "_kiteframe/run/event" => decode(params).map(EventCursorDto::into_command),
        "_kiteframe/connector/register" => decode_connector_registration(params),
        "_kiteframe/connector/event" => decode_connector_event(params),
        "_kiteframe/context/resolve" => decode_context_resolution(params),
        "_kiteframe/context/plugin-unavailable" => decode_context_plugin_unavailable(params),
        _ => Err(ProtocolError::UnsupportedMethod(method.to_owned())),
    }
}

fn decode<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, ProtocolError> {
    serde_json::from_value(params).map_err(|error| ProtocolError::InvalidPayload(error.to_string()))
}

type Meta = Option<serde_json::Map<String, Value>>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GetAgentExecutionDto {
    session_id: SessionId,
    task_id: UserTaskId,
    #[serde(default, rename = "_meta")]
    _meta: Meta,
}

impl GetAgentExecutionDto {
    fn into_command(self) -> ApplicationCommand {
        ApplicationCommand::GetAgentExecution(GetAgentExecution {
            session_id: self.session_id,
            task_id: self.task_id,
        })
    }
}

/// Takes no session: an assignment belongs to its principal, not to the session that
/// started it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GetAssignmentDto {
    task_id: UserTaskId,
    #[serde(default, rename = "_meta")]
    _meta: Meta,
}

impl GetAssignmentDto {
    fn into_command(self) -> ApplicationCommand {
        ApplicationCommand::GetAssignment(GetAssignment {
            task_id: self.task_id,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ListAssignmentsDto {
    #[serde(default)]
    phase: Option<Phase>,
    #[serde(default)]
    before: Option<UserTaskId>,
    limit: u32,
    #[serde(default, rename = "_meta")]
    _meta: Meta,
}

impl ListAssignmentsDto {
    fn into_command(self) -> ApplicationCommand {
        ApplicationCommand::ListAssignments(ListAssignments {
            phase: self.phase,
            before: self.before,
            limit: self.limit,
        })
    }
}

/// Takes no session and no revision: a stop authorizes by principal and must win any race.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StopAssignmentDto {
    task_id: UserTaskId,
    #[serde(default, rename = "_meta")]
    _meta: Meta,
}

impl StopAssignmentDto {
    fn into_command(self) -> ApplicationCommand {
        ApplicationCommand::StopAssignment(StopAssignment {
            task_id: self.task_id,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AgentEventCursorDto {
    session_id: SessionId,
    task_id: UserTaskId,
    after: i64,
    limit: u32,
    #[serde(default, rename = "_meta")]
    _meta: Meta,
}

impl AgentEventCursorDto {
    fn into_command(self) -> ApplicationCommand {
        ApplicationCommand::ReplayAgentEvents(AgentEventCursor {
            session_id: self.session_id,
            task_id: self.task_id,
            after: self.after,
            limit: self.limit,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GetTaskDto {
    session_id: SessionId,
    task_id: crate::UserTaskId,
    #[serde(default, rename = "_meta")]
    _meta: Meta,
}

impl GetTaskDto {
    fn into_command(self) -> ApplicationCommand {
        ApplicationCommand::GetTask(GetUserTask {
            session_id: self.session_id,
            task_id: self.task_id,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PublishDto {
    source: String,
    #[serde(default, rename = "_meta")]
    _meta: Meta,
}

impl PublishDto {
    fn into_command(self, expected_kind: Option<DefinitionKind>) -> ApplicationCommand {
        ApplicationCommand::Publish(PublishDefinition {
            expected_kind,
            source: self.source,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StartDto {
    session_id: SessionId,
    workflow_name: String,
    version: Option<u32>,
    input: Value,
    idempotency_key: IdempotencyKey,
    #[serde(default, rename = "_meta")]
    _meta: Meta,
}

impl StartDto {
    fn into_command(self) -> ApplicationCommand {
        ApplicationCommand::Start(StartRun {
            session_id: self.session_id,
            workflow_name: self.workflow_name,
            version: self.version,
            input: self.input,
            idempotency_key: self.idempotency_key,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GetDto {
    run_id: RunId,
    #[serde(default, rename = "_meta")]
    _meta: Meta,
}

impl GetDto {
    fn into_command(self) -> ApplicationCommand {
        ApplicationCommand::Get(GetRun {
            run_id: self.run_id,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AnswerDto {
    session_id: SessionId,
    run_id: RunId,
    question_id: uuid::Uuid,
    answer: Value,
    idempotency_key: IdempotencyKey,
    #[serde(default, rename = "_meta")]
    _meta: Meta,
}

impl AnswerDto {
    fn into_command(self) -> ApplicationCommand {
        ApplicationCommand::Answer(AnswerQuestion {
            session_id: self.session_id,
            run_id: self.run_id,
            question_id: self.question_id,
            answer: self.answer,
            idempotency_key: self.idempotency_key,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CancelDto {
    session_id: SessionId,
    run_id: RunId,
    reason: Option<String>,
    idempotency_key: IdempotencyKey,
    #[serde(default, rename = "_meta")]
    _meta: Meta,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RetryRecoveryDto {
    session_id: SessionId,
    run_id: RunId,
    tool_call_id: uuid::Uuid,
    #[serde(default, rename = "_meta")]
    _meta: Meta,
}

impl RetryRecoveryDto {
    fn into_command(self) -> ApplicationCommand {
        ApplicationCommand::RetryRecovery(RetryRecovery {
            session_id: self.session_id,
            run_id: self.run_id,
            tool_call_id: self.tool_call_id,
        })
    }
}

impl CancelDto {
    fn into_command(self) -> ApplicationCommand {
        ApplicationCommand::Cancel(CancelRun {
            session_id: self.session_id,
            run_id: self.run_id,
            reason: self.reason,
            idempotency_key: self.idempotency_key,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdatePolicyDto {
    expected_revision: PolicyRevision,
    idempotency_key: IdempotencyKey,
    policy: SessionPolicy,
    #[serde(default, rename = "_meta")]
    _meta: Meta,
}

impl UpdatePolicyDto {
    fn into_command(self) -> ApplicationCommand {
        ApplicationCommand::UpdatePolicy(UpdateSessionPolicy {
            expected_revision: self.expected_revision,
            idempotency_key: self.idempotency_key,
            policy: self.policy,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EventCursorDto {
    run_id: RunId,
    after: i64,
    limit: u32,
    #[serde(default, rename = "_meta")]
    _meta: Meta,
}

impl EventCursorDto {
    fn into_command(self) -> ApplicationCommand {
        ApplicationCommand::ReplayEvents(EventCursor {
            run_id: self.run_id,
            after: self.after,
            limit: self.limit,
        })
    }
}
