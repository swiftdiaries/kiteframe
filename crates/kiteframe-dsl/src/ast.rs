use std::collections::BTreeMap;

use super::Span;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceFile {
    pub span: Span,
    pub records: Vec<RecordAst>,
    pub definition: DefinitionAst,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DefinitionAst {
    Workflow(WorkflowAst),
    Agent(AgentAst),
    PersistentAgent(PersistentAgentAst),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordAst {
    pub name: String,
    pub fields: Vec<FieldAst>,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FieldAst {
    pub name: String,
    pub ty: TypeAst,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkflowAst {
    pub name: String,
    pub inputs: Vec<FieldAst>,
    pub result: TypeAst,
    pub entry: CallAst,
    pub limits: BTreeMap<String, u64>,
    pub tasks: Vec<TaskAst>,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentAst {
    pub name: String,
    pub inputs: Vec<FieldAst>,
    pub result: TypeAst,
    pub entry: CallAst,
    pub events: Vec<EventDeclarationAst>,
    pub context: Option<Box<ContextDeclarationAst>>,
    pub wait: Option<Box<WaitDeclarationAst>>,
    pub limits: BTreeMap<String, u64>,
    pub tasks: Vec<TaskAst>,
    pub span: Span,
}

/// An agent declared without `->`: a goal, a timer wake and an elapsed limit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PersistentAgentAst {
    pub name: String,
    pub inputs: Vec<FieldAst>,
    pub goal: Vec<GoalConditionAst>,
    pub wake_every: DurationAst,
    pub elapsed: DurationAst,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GoalConditionAst {
    pub name: String,
    pub evidence_type: String,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DurationAst {
    pub seconds: u64,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextDeclarationAst {
    pub binding: String,
    pub evidence_type: String,
    pub subject: BTreeMap<String, String>,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WaitDeclarationAst {
    pub binding: String,
    pub event_type: String,
    pub correlation: BTreeMap<String, String>,
    pub approval: String,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EventDeclarationAst {
    pub event_type: String,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskAst {
    pub name: String,
    pub inputs: Vec<FieldAst>,
    pub result: TypeAst,
    pub model_role: Option<ModelRoleAst>,
    pub prompt: PromptAst,
    pub tools: Vec<String>,
    pub outcomes: Vec<OutcomeAst>,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelRoleAst {
    Reasoning,
    Coding,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PromptAst {
    pub text: String,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutcomeAst {
    pub name: String,
    pub fields: Vec<FieldAst>,
    pub statements: Vec<StatementAst>,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallAst {
    pub binding: Option<String>,
    pub task: String,
    pub arguments: Vec<ArgumentAst>,
    pub context: ContextModeAst,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextModeAst {
    Legacy,
    Isolated,
    Kept,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArgumentAst {
    pub name: String,
    pub value: ValueRefAst,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CriterionEvidenceAst {
    pub criterion_id: String,
    pub evidence: ValueRefAst,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlockGoalAst {
    pub blocked_when_index: u16,
    pub reason_code: ValueRefAst,
    pub explanation: ValueRefAst,
    pub evidence: Vec<ValueRefAst>,
    pub unlock_conditions: Vec<ValueRefAst>,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StatementAst {
    Call(CallAst),
    Parallel(Vec<CallAst>),
    Ask {
        binding: String,
        answer_type: TypeAst,
        question: ValueRefAst,
    },
    Goto(CallAst),
    Done(ValueRefAst),
    Fail {
        code: ValueRefAst,
        message: ValueRefAst,
    },
    CompleteGoal(Vec<CriterionEvidenceAst>),
    BlockGoal(BlockGoalAst),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TypeAst {
    String,
    Integer,
    Number,
    Boolean,
    Named(String),
    Optional(Box<TypeAst>),
    List(Box<TypeAst>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ValueRefAst {
    Binding(String),
    String(String),
    Number(String),
    Boolean(bool),
    Null,
}
