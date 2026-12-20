#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentTaskEventKind {
    AgentStarted,
    CommandClaimed,
    RuntimeTransitionCommitted,
    RuntimeCommandUnavailable,
    GoalCompleted,
    GoalBlocked,
    TaskPaused,
    TaskResumed,
    TaskCancelled,
    TaskFailed,
    TaskSucceeded,
}

impl AgentTaskEventKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AgentStarted => "agent.started",
            Self::CommandClaimed => "command.claimed",
            Self::RuntimeTransitionCommitted => "runtime.transition_committed",
            Self::RuntimeCommandUnavailable => "runtime.command_unavailable",
            Self::GoalCompleted => "goal.completed",
            Self::GoalBlocked => "goal.blocked",
            Self::TaskPaused => "task.paused",
            Self::TaskResumed => "task.resumed",
            Self::TaskCancelled => "task.cancelled",
            Self::TaskFailed => "task.failed",
            Self::TaskSucceeded => "task.succeeded",
        }
    }

    /// Returns `None` for any string `as_str` does not produce.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "agent.started" => Some(Self::AgentStarted),
            "command.claimed" => Some(Self::CommandClaimed),
            "runtime.transition_committed" => Some(Self::RuntimeTransitionCommitted),
            "runtime.command_unavailable" => Some(Self::RuntimeCommandUnavailable),
            "goal.completed" => Some(Self::GoalCompleted),
            "goal.blocked" => Some(Self::GoalBlocked),
            "task.paused" => Some(Self::TaskPaused),
            "task.resumed" => Some(Self::TaskResumed),
            "task.cancelled" => Some(Self::TaskCancelled),
            "task.failed" => Some(Self::TaskFailed),
            "task.succeeded" => Some(Self::TaskSucceeded),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentTaskEvent {
    pub sequence: u64,
    pub kind: AgentTaskEventKind,
    pub metadata: serde_json::Value,
    pub task_revision: u64,
    pub goal_revision: u64,
    pub created_at: time::OffsetDateTime,
}
