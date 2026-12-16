use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::{ToolCatalogSnapshot, canonical_sha256};

mod persistent_agent;

use super::{
    AgentAst, ArgumentAst, CallAst, CompiledAgent, CompiledCall, CompiledCallBinding,
    CompiledContextDeclaration, CompiledDefinition, CompiledOutcome, CompiledStatement,
    CompiledTask, CompiledToolBinding, CompiledType, CompiledValue, CompiledWaitDeclaration,
    CompletionContract, ContextMode, ContextModeAst, DefinitionAst, DefinitionKind, Diagnostic,
    FieldAst, Limits, ModelRole, ModelRoleAst, SourceFile, Span, StatementAst, TaskAst, TypeAst,
    ValueRefAst, WorkflowAst, parse_report,
};

const COMPILER_RESERVED_NAMES: &[&str] = &["complete_task", "outcome"];
const AGENT_RESERVED_WORDS: &[&str] = &[
    "agent",
    "workflow",
    "type",
    "task",
    "entry",
    "events",
    "limits",
    "model",
    "reasoning",
    "coding",
    "prompt",
    "tools",
    "on",
    "call",
    "return",
    "fork",
    "join",
    "context",
    "isolated",
    "kept",
    "done",
    "fail",
    "ask",
    "start",
    "goto",
    "parallel",
    "true",
    "false",
    "null",
];
const MAX_DIAGNOSTICS: usize = 64;

#[derive(Clone, Debug)]
pub struct Compilation {
    pub definition: CompiledDefinition,
    pub diagnostics: Vec<Diagnostic>,
}

/// Parses and compiles one author-authored definition against a principal-visible catalog.
pub fn compile(
    source: &str,
    catalog: &ToolCatalogSnapshot,
    ceilings: &Limits,
) -> Result<CompiledDefinition, Vec<Diagnostic>> {
    compile_report(source, catalog, ceilings).map(|value| value.definition)
}

/// Compiles a workflow or an agent written with `->`. An agent without `->` is refused here;
/// use [`compile_source`] for it.
pub fn compile_report(
    source: &str,
    catalog: &ToolCatalogSnapshot,
    ceilings: &Limits,
) -> Result<Compilation, Vec<Diagnostic>> {
    match compile_source(source, catalog, ceilings)? {
        CompiledSource::Definition(compilation) => Ok(*compilation),
        CompiledSource::Agent(_) => Err(vec![Diagnostic::error(
            "persistent_agent_form",
            "an agent without `->` compiles to CompiledAgent through compile_source",
            Span {
                start: 0,
                end: source.len(),
            },
        )]),
    }
}

/// The result of compiling one source file, whichever form it declares.
#[derive(Clone, Debug)]
pub enum CompiledSource {
    Definition(Box<Compilation>),
    Agent(CompiledAgent),
}

impl CompiledSource {
    pub const fn definition_kind(&self) -> DefinitionKind {
        match self {
            Self::Definition(compilation) => compilation.definition.definition_kind,
            Self::Agent(_) => DefinitionKind::Agent,
        }
    }
}

pub fn compile_source(
    source: &str,
    catalog: &ToolCatalogSnapshot,
    ceilings: &Limits,
) -> Result<CompiledSource, Vec<Diagnostic>> {
    let parsed = parse_report(
        source,
        super::ParseLimits {
            max_source_bytes: 256 * 1024,
            max_tokens: 32 * 1024,
            max_identifier_bytes: 256,
            max_nesting: 64,
            max_diagnostics: MAX_DIAGNOSTICS,
        },
    )?;
    let view = match &parsed.source.definition {
        DefinitionAst::Workflow(workflow) => DefinitionView::workflow(workflow),
        DefinitionAst::Agent(agent) => DefinitionView::agent(agent),
        DefinitionAst::PersistentAgent(agent) => {
            return persistent_agent::compile(source, &parsed.source, agent, ceilings)
                .map(CompiledSource::Agent);
        }
    };
    Compiler::new(
        source,
        &parsed.source,
        view,
        catalog,
        ceilings,
        parsed.diagnostics,
        MAX_DIAGNOSTICS,
    )
    .compile()
    .map(|compilation| CompiledSource::Definition(Box::new(compilation)))
}

struct DefinitionView<'a> {
    kind: DefinitionKind,
    dsl_version: u8,
    name: &'a str,
    inputs: &'a [FieldAst],
    result: &'a TypeAst,
    entry: &'a CallAst,
    limits: &'a BTreeMap<String, u64>,
    events: Vec<&'a str>,
    context: Option<&'a super::ContextDeclarationAst>,
    wait: Option<&'a super::WaitDeclarationAst>,
    tasks: &'a [TaskAst],
    span: Span,
}

struct Compiler<'a> {
    source: &'a str,
    ast: &'a SourceFile,
    view: DefinitionView<'a>,
    catalog: &'a ToolCatalogSnapshot,
    ceilings: &'a Limits,
    diagnostics: Vec<Diagnostic>,
    remaining_diagnostics: usize,
    had_error: bool,
    records: BTreeMap<String, BTreeMap<String, CompiledType>>,
    task_asts: BTreeMap<String, &'a super::TaskAst>,
    task_inputs: BTreeMap<String, BTreeMap<String, CompiledType>>,
    task_results: BTreeMap<String, CompiledType>,
    call_edges: BTreeMap<String, BTreeSet<String>>,
    reachability_edges: BTreeMap<String, BTreeSet<String>>,
    all_tool_bindings: BTreeMap<String, CompiledToolBinding>,
}

impl<'a> DefinitionView<'a> {
    fn workflow(workflow: &'a WorkflowAst) -> Self {
        Self {
            kind: DefinitionKind::Workflow,
            dsl_version: 1,
            name: &workflow.name,
            inputs: &workflow.inputs,
            result: &workflow.result,
            entry: &workflow.entry,
            limits: &workflow.limits,
            events: Vec::new(),
            context: None,
            wait: None,
            tasks: &workflow.tasks,
            span: workflow.span,
        }
    }

    fn agent(agent: &'a AgentAst) -> Self {
        Self {
            kind: DefinitionKind::Agent,
            dsl_version: 2,
            name: &agent.name,
            inputs: &agent.inputs,
            result: &agent.result,
            entry: &agent.entry,
            limits: &agent.limits,
            events: agent
                .events
                .iter()
                .map(|event| event.event_type.as_str())
                .collect(),
            context: agent.context.as_deref(),
            wait: agent.wait.as_deref(),
            tasks: &agent.tasks,
            span: agent.span,
        }
    }
}

impl<'a> Compiler<'a> {
    fn new(
        source: &'a str,
        ast: &'a SourceFile,
        view: DefinitionView<'a>,
        catalog: &'a ToolCatalogSnapshot,
        ceilings: &'a Limits,
        diagnostics: Vec<Diagnostic>,
        max_diagnostics: usize,
    ) -> Self {
        Self {
            source,
            ast,
            view,
            catalog,
            ceilings,
            remaining_diagnostics: max_diagnostics.saturating_sub(diagnostics.len()),
            diagnostics,
            had_error: false,
            records: BTreeMap::new(),
            task_asts: BTreeMap::new(),
            task_inputs: BTreeMap::new(),
            task_results: BTreeMap::new(),
            call_edges: BTreeMap::new(),
            reachability_edges: BTreeMap::new(),
            all_tool_bindings: BTreeMap::new(),
        }
    }

    fn compile(mut self) -> Result<Compilation, Vec<Diagnostic>> {
        let definition_name = self.view.name.to_owned();
        self.reject_reserved(&definition_name, self.view.span);
        self.collect_records();
        self.collect_tasks();
        let inputs = self.compile_fields(self.view.inputs, "definition input");
        let result = self.compile_type(self.view.result, self.view.span);
        self.check_limits();
        let (context, wait) = self.compile_ingress_declarations(&inputs);

        let entry = self.compile_call(self.view.entry, &inputs, None, self.view.span);
        if let Some(entry_task) = self.task_results.get(&self.view.entry.task)
            && *entry_task != result
        {
            self.error(
                "definition entry task result must match definition result",
                self.view.entry.span,
            );
        }

        let task_names = self.task_asts.keys().cloned().collect::<Vec<_>>();
        let mut tasks = BTreeMap::new();
        for name in task_names {
            if let Some(task) = self.compile_task(&name) {
                tasks.insert(name, task);
            }
        }

        self.reject_recursive_calls();
        self.reject_unreachable_tasks(&self.view.entry.task);

        if self.had_error {
            return Err(self.diagnostics);
        }

        let events = self
            .view
            .events
            .iter()
            .map(|event| (*event).to_owned())
            .collect::<Vec<_>>();
        let tool_bindings = std::mem::take(&mut self.all_tool_bindings)
            .into_values()
            .collect::<Vec<_>>();
        let definition_hash = match self.view.kind {
            DefinitionKind::Workflow => {
                workflow_definition_hash(self.source, self.view.dsl_version, &tool_bindings)
            }
            DefinitionKind::Agent => agent_definition_hash(
                self.source,
                self.view.dsl_version,
                &agent_hash_metadata(&events, &entry, &tasks),
                &tool_bindings,
            ),
        };
        let definition_hash = match definition_hash {
            Ok(definition_hash) => definition_hash,
            Err(error) => {
                self.error(error, self.ast.span);
                return Err(self.diagnostics);
            }
        };
        let definition = CompiledDefinition {
            dsl_version: self.view.dsl_version,
            definition_kind: self.view.kind,
            name: self.view.name.to_owned(),
            source: self.source.to_owned(),
            definition_hash,
            inputs,
            result,
            entry,
            limits: self.view.limits.clone(),
            events,
            context,
            wait,
            records: self.records,
            tasks,
            tool_bindings,
        };
        Ok(Compilation {
            definition,
            diagnostics: self.diagnostics,
        })
    }

    fn compile_ingress_declarations(
        &mut self,
        definition_inputs: &BTreeMap<String, CompiledType>,
    ) -> (
        Option<CompiledContextDeclaration>,
        Option<CompiledWaitDeclaration>,
    ) {
        let (Some(context), Some(wait)) = (self.view.context, self.view.wait) else {
            if self.view.context.is_some() || self.view.wait.is_some() {
                self.error(
                    "context and wait declarations must be present together",
                    self.view.span,
                );
            }
            return (None, None);
        };
        if self.view.kind != DefinitionKind::Agent {
            self.error("ingress declarations require an agent", self.view.span);
            return (None, None);
        }
        if context.binding == wait.binding {
            self.error("context and wait bindings must be distinct", wait.span);
        }
        for (kind, value, span) in [
            (
                "context evidence type",
                context.evidence_type.as_str(),
                context.span,
            ),
            ("wait event type", wait.event_type.as_str(), wait.span),
        ] {
            if !crate::ingress::valid_semantic_name(value) {
                self.error(
                    format!("{kind} must be a lowercase dotted semantic name ending in .v<positive integer>"),
                    span,
                );
            }
        }
        if !self.view.events.is_empty()
            && !self
                .view
                .events
                .iter()
                .any(|event| *event == wait.event_type)
        {
            self.error(
                "wait event type must be declared in agent events",
                wait.span,
            );
        }
        self.validate_declaration_map(
            "context subject",
            &context.subject,
            definition_inputs,
            context.span,
        );
        self.validate_declaration_map(
            "wait correlation",
            &wait.correlation,
            definition_inputs,
            wait.span,
        );
        if wait.approval.is_empty() || wait.approval.len() > 512 {
            self.error("wait approval must contain at most 512 bytes", wait.span);
        }
        (
            Some(CompiledContextDeclaration {
                binding: context.binding.clone(),
                evidence_type: context.evidence_type.clone(),
                subject: context.subject.clone(),
            }),
            Some(CompiledWaitDeclaration {
                binding: wait.binding.clone(),
                event_type: wait.event_type.clone(),
                correlation: wait.correlation.clone(),
                approval: wait.approval.clone(),
            }),
        )
    }

    fn validate_declaration_map(
        &mut self,
        kind: &str,
        values: &BTreeMap<String, String>,
        definition_inputs: &BTreeMap<String, CompiledType>,
        span: Span,
    ) {
        if values.is_empty() || values.len() > 16 {
            self.error(
                format!("{kind} must contain between 1 and 16 entries"),
                span,
            );
        }
        for binding in values.values() {
            let Some(ty) = definition_inputs.get(binding) else {
                self.error(format!("{kind} binding must name a definition input"), span);
                continue;
            };
            if !matches!(
                ty,
                CompiledType::String
                    | CompiledType::Integer
                    | CompiledType::Number
                    | CompiledType::Boolean
            ) {
                self.error(format!("{kind} binding must have a scalar type"), span);
            }
        }
    }

    fn collect_records(&mut self) {
        for record in &self.ast.records {
            self.reject_reserved(&record.name, record.span);
            if self.records.contains_key(&record.name) {
                self.error("record declaration is duplicated", record.span);
                continue;
            }
            self.records.insert(record.name.clone(), BTreeMap::new());
        }
        for record in &self.ast.records {
            if !self.records.contains_key(&record.name) {
                continue;
            }
            let fields = self.compile_fields(&record.fields, "record field");
            self.records.insert(record.name.clone(), fields);
        }
    }

    fn collect_tasks(&mut self) {
        for task in self.view.tasks {
            self.reject_reserved(&task.name, task.span);
            if self.task_asts.insert(task.name.clone(), task).is_some() {
                self.error("task declaration is duplicated", task.span);
            }
        }
        let tasks = self.task_asts.clone();
        for (name, task) in tasks {
            let inputs = self.compile_fields(&task.inputs, "task input");
            let result = self.compile_type(&task.result, task.span);
            self.task_inputs.insert(name.clone(), inputs);
            self.task_results.insert(name, result);
        }
    }

    fn compile_task(&mut self, name: &str) -> Option<CompiledTask> {
        let task = self.task_asts.get(name).copied()?;
        let inputs = self.task_inputs.get(name).cloned().unwrap_or_default();
        let result = self
            .task_results
            .get(name)
            .cloned()
            .unwrap_or(CompiledType::String);
        let tools = self.compile_tools(task);
        let mut outcomes = BTreeMap::new();
        let mut completion_outcomes = BTreeMap::new();
        let mut union_fields = BTreeMap::new();

        for outcome in &task.outcomes {
            self.reject_reserved(&outcome.name, outcome.span);
            if outcomes.contains_key(&outcome.name) {
                self.error("outcome handler is duplicated", outcome.span);
                continue;
            }
            let fields = self.compile_fields(&outcome.fields, "outcome field");
            for (field, ty) in &fields {
                if let Some(existing) = union_fields.get(field)
                    && existing != &nullable(ty.clone())
                {
                    self.error(
                        "outcome fields with the same name must have compatible types",
                        outcome.span,
                    );
                } else {
                    union_fields.insert(field.clone(), nullable(ty.clone()));
                }
            }
            let mut scope = inputs.clone();
            for (field, ty) in &fields {
                self.insert_binding(&mut scope, field, ty.clone(), outcome.span);
            }
            if self.view.kind == DefinitionKind::Agent {
                scope.insert("current_evidence".to_owned(), CompiledType::String);
            }
            let statements =
                self.compile_statements(name, &result, &mut scope, &outcome.statements);
            completion_outcomes.insert(outcome.name.clone(), fields.clone());
            outcomes.insert(outcome.name.clone(), CompiledOutcome { fields, statements });
        }

        Some(CompiledTask {
            inputs,
            result,
            model_role: task.model_role.map(|role| match role {
                ModelRoleAst::Reasoning => ModelRole::Reasoning,
                ModelRoleAst::Coding => ModelRole::Coding,
            }),
            prompt: task.prompt.text.clone(),
            tools,
            outcomes,
            completion: CompletionContract {
                outcomes: completion_outcomes,
                required_nullable_fields: union_fields,
            },
        })
    }

    fn compile_tools(&mut self, task: &super::TaskAst) -> Vec<CompiledToolBinding> {
        let mut seen = BTreeSet::new();
        let mut tools = Vec::new();
        for declared in &task.tools {
            self.reject_reserved(declared, task.span);
            if !seen.insert(declared.clone()) {
                self.error("task tool declaration is duplicated", task.span);
                continue;
            }
            let mut matches = self
                .catalog
                .tools()
                .iter()
                .filter(|(qualified, _)| {
                    *qualified == declared
                        || (self.view.kind == DefinitionKind::Agent
                            && qualified.replace('/', "_") == *declared)
                        || qualified
                            .rsplit_once('/')
                            .is_some_and(|(_, short)| short == declared)
                })
                .collect::<Vec<_>>();
            matches.sort_by(|left, right| left.0.cmp(right.0));
            match matches.as_slice() {
                [] => self.error(
                    "declared tool is not in the visible tool catalog",
                    task.span,
                ),
                [(qualified_name, descriptor)] => {
                    if let Err(error) = self
                        .catalog
                        .resolve(qualified_name, descriptor.descriptor_digest())
                    {
                        self.error(
                            format!("visible tool contract is invalid: {error}"),
                            task.span,
                        );
                        continue;
                    }
                    let binding = CompiledToolBinding {
                        qualified_name: (*qualified_name).clone(),
                        catalog_epoch_id: self.catalog.epoch_id().clone(),
                        descriptor_digest: descriptor.descriptor_digest().to_owned(),
                        descriptor: (*descriptor).clone(),
                    };
                    self.all_tool_bindings
                        .entry(binding.qualified_name.clone())
                        .or_insert_with(|| binding.clone());
                    tools.push(binding);
                }
                _ => self.error(
                    "declared tool name is ambiguous in the visible tool catalog",
                    task.span,
                ),
            }
        }
        tools.sort_by(|left, right| left.qualified_name.cmp(&right.qualified_name));
        tools
    }

    fn compile_statements(
        &mut self,
        current_task: &str,
        current_result: &CompiledType,
        scope: &mut BTreeMap<String, CompiledType>,
        statements: &[StatementAst],
    ) -> Vec<CompiledStatement> {
        let mut compiled = Vec::new();
        for statement in statements {
            match statement {
                StatementAst::Call(call) => {
                    let value = self.compile_call(call, scope, Some(current_task), self.ast.span);
                    self.register_call_edge(current_task, &call.task);
                    let binding = call.binding.clone().unwrap_or_default();
                    self.reject_reserved(&binding, call.span);
                    if let Some(result) = self.task_results.get(&call.task).cloned() {
                        self.insert_binding(scope, &binding, result, call.span);
                    }
                    compiled.push(CompiledStatement::Call {
                        binding,
                        call: value,
                    });
                }
                StatementAst::Parallel(calls) => {
                    if calls.is_empty() {
                        self.error("parallel block must not be empty", self.ast.span);
                    }
                    if calls.len() as u64 > self.effective_limit("parallel_branches") {
                        self.error(
                            "parallel branch count exceeds definition limit",
                            self.ast.span,
                        );
                    }
                    let before_parallel = scope.clone();
                    let mut additions = BTreeMap::new();
                    let mut values = Vec::new();
                    for call in calls {
                        let value = self.compile_call(
                            call,
                            &before_parallel,
                            Some(current_task),
                            self.ast.span,
                        );
                        self.register_call_edge(current_task, &call.task);
                        let binding = call.binding.clone().unwrap_or_default();
                        self.reject_reserved(&binding, call.span);
                        if let Some(result) = self.task_results.get(&call.task).cloned() {
                            if additions.contains_key(&binding) || scope.contains_key(&binding) {
                                self.error("parallel result binding is duplicated", call.span);
                            } else {
                                additions.insert(binding.clone(), result);
                            }
                        }
                        values.push(CompiledCallBinding {
                            binding,
                            call: value,
                        });
                    }
                    scope.extend(additions);
                    compiled.push(CompiledStatement::Parallel { calls: values });
                }
                StatementAst::Ask {
                    binding,
                    answer_type,
                    question,
                } => {
                    self.reject_reserved(binding, self.ast.span);
                    let ty = self.compile_type(answer_type, self.ast.span);
                    self.expect_value_type(question, scope, &CompiledType::String, self.ast.span);
                    self.insert_binding(scope, binding, ty.clone(), self.ast.span);
                    compiled.push(CompiledStatement::Ask {
                        binding: binding.clone(),
                        answer_type: ty,
                        question: self.compiled_value(question),
                    });
                }
                StatementAst::Goto(call) => {
                    let value = self.compile_call(call, scope, Some(current_task), self.ast.span);
                    if let Some(target_result) = self.task_results.get(&call.task)
                        && target_result != current_result
                    {
                        self.error(
                            "goto target result must match the current task result",
                            call.span,
                        );
                    }
                    compiled.push(CompiledStatement::Goto { call: value });
                }
                StatementAst::Done(value) => {
                    self.expect_value_type(value, scope, current_result, self.ast.span);
                    compiled.push(CompiledStatement::Done {
                        value: self.compiled_value(value),
                    });
                }
                StatementAst::Fail { code, message } => {
                    self.expect_value_type(code, scope, &CompiledType::String, self.ast.span);
                    self.expect_value_type(message, scope, &CompiledType::String, self.ast.span);
                    compiled.push(CompiledStatement::Fail {
                        code: self.compiled_value(code),
                        message: self.compiled_value(message),
                    });
                }
                StatementAst::CompleteGoal(criteria) => {
                    let mut criterion_evidence = BTreeMap::new();
                    for criterion in criteria {
                        self.expect_value_type(
                            &criterion.evidence,
                            scope,
                            &CompiledType::String,
                            criterion.span,
                        );
                        if criterion_evidence
                            .insert(
                                criterion.criterion_id.clone(),
                                self.compiled_value(&criterion.evidence),
                            )
                            .is_some()
                        {
                            self.error("goal completion criterion is duplicated", criterion.span);
                        }
                    }
                    compiled.push(CompiledStatement::CompleteGoal { criterion_evidence });
                }
                StatementAst::BlockGoal(block) => {
                    for value in std::iter::once(&block.reason_code)
                        .chain(std::iter::once(&block.explanation))
                        .chain(block.evidence.iter())
                        .chain(block.unlock_conditions.iter())
                    {
                        self.expect_value_type(value, scope, &CompiledType::String, block.span);
                    }
                    compiled.push(CompiledStatement::BlockGoal {
                        blocked_when_index: block.blocked_when_index,
                        reason_code: self.compiled_value(&block.reason_code),
                        explanation: self.compiled_value(&block.explanation),
                        evidence: block
                            .evidence
                            .iter()
                            .map(|value| self.compiled_value(value))
                            .collect(),
                        unlock_conditions: block
                            .unlock_conditions
                            .iter()
                            .map(|value| self.compiled_value(value))
                            .collect(),
                    });
                }
            }
        }
        compiled
    }

    fn compile_call(
        &mut self,
        call: &CallAst,
        scope: &BTreeMap<String, CompiledType>,
        caller: Option<&str>,
        fallback_span: Span,
    ) -> CompiledCall {
        self.reject_reserved(&call.task, call.span);
        if let Some(caller) = caller {
            self.reachability_edges
                .entry(caller.to_owned())
                .or_default()
                .insert(call.task.clone());
        }
        let Some(expected) = self.task_inputs.get(&call.task).cloned() else {
            self.error("call target task does not exist", call.span);
            return CompiledCall {
                task: call.task.clone(),
                arguments: BTreeMap::new(),
                context: compile_context(call.context),
            };
        };
        let mut supplied = BTreeMap::new();
        for ArgumentAst { name, value, span } in &call.arguments {
            self.reject_reserved(name, *span);
            if supplied.insert(name.clone(), value).is_some() {
                self.error("call argument is duplicated", *span);
            }
        }
        for (name, ty) in &expected {
            match supplied.get(name) {
                Some(value) => self.expect_value_type(value, scope, ty, call.span),
                None if matches!(ty, CompiledType::Optional(_)) => {}
                None => self.error("call is missing a required argument", call.span),
            }
        }
        for name in supplied.keys() {
            if !expected.contains_key(name) {
                self.error("call contains an unknown argument", call.span);
            }
        }
        let arguments = expected
            .iter()
            .map(|(name, ty)| {
                let value = supplied
                    .get(name)
                    .map_or(CompiledValue::Null, |value| self.compiled_value(value));
                if !matches!(ty, CompiledType::Optional(_)) && matches!(value, CompiledValue::Null)
                {
                    self.error("call is missing a required argument", fallback_span);
                }
                (name.clone(), value)
            })
            .collect();
        CompiledCall {
            task: call.task.clone(),
            arguments,
            context: compile_context(call.context),
        }
    }

    fn compile_fields(
        &mut self,
        fields: &[FieldAst],
        kind: &str,
    ) -> BTreeMap<String, CompiledType> {
        let mut compiled = BTreeMap::new();
        for field in fields {
            self.reject_reserved(&field.name, field.span);
            if self.view.kind == DefinitionKind::Agent
                && kind != "record field"
                && field.name == "current_evidence"
            {
                self.diagnostic_error(
                    "reserved_current_evidence_binding",
                    "current_evidence is an immutable kernel binding",
                    field.span,
                );
            }
            let ty = self.compile_type(&field.ty, field.span);
            if compiled.insert(field.name.clone(), ty).is_some() {
                self.error(format!("{kind} is duplicated"), field.span);
            }
        }
        compiled
    }

    fn compile_type(&mut self, ty: &TypeAst, span: Span) -> CompiledType {
        match ty {
            TypeAst::String => CompiledType::String,
            TypeAst::Integer => CompiledType::Integer,
            TypeAst::Number => CompiledType::Number,
            TypeAst::Boolean => CompiledType::Boolean,
            TypeAst::Named(name) => {
                self.reject_reserved(name, span);
                if !self.records.contains_key(name) {
                    self.error("type references an unknown closed record", span);
                }
                CompiledType::Record(name.clone())
            }
            TypeAst::Optional(inner) => {
                CompiledType::Optional(Box::new(self.compile_type(inner, span)))
            }
            TypeAst::List(inner) => CompiledType::List(Box::new(self.compile_type(inner, span))),
        }
    }

    fn expect_value_type(
        &mut self,
        value: &ValueRefAst,
        scope: &BTreeMap<String, CompiledType>,
        expected: &CompiledType,
        span: Span,
    ) {
        let actual = match value {
            ValueRefAst::Binding(name) => match scope.get(name) {
                Some(ty) => ty.clone(),
                None => {
                    self.error("value references an unbound name", span);
                    return;
                }
            },
            ValueRefAst::String(_) => CompiledType::String,
            ValueRefAst::Number(value) => {
                if value.contains('.') {
                    CompiledType::Number
                } else {
                    CompiledType::Integer
                }
            }
            ValueRefAst::Boolean(_) => CompiledType::Boolean,
            ValueRefAst::Null => CompiledType::Optional(Box::new(CompiledType::String)),
        };
        let optional_inner_is_valid = match expected {
            CompiledType::Optional(inner) => {
                matches!(value, ValueRefAst::Null) || actual == **inner || actual == *expected
            }
            _ => false,
        };
        if !optional_inner_is_valid && actual != *expected {
            self.error("value type does not match its declared type", span);
        }
    }

    fn compiled_value(&self, value: &ValueRefAst) -> CompiledValue {
        match value {
            ValueRefAst::Binding(value) => CompiledValue::Binding(value.clone()),
            ValueRefAst::String(value) => CompiledValue::String(value.clone()),
            ValueRefAst::Number(value) => CompiledValue::Number(value.clone()),
            ValueRefAst::Boolean(value) => CompiledValue::Boolean(*value),
            ValueRefAst::Null => CompiledValue::Null,
        }
    }

    fn insert_binding(
        &mut self,
        scope: &mut BTreeMap<String, CompiledType>,
        name: &str,
        ty: CompiledType,
        span: Span,
    ) {
        if scope.insert(name.to_owned(), ty).is_some() {
            self.error("binding name is duplicated", span);
        }
    }

    fn register_call_edge(&mut self, caller: &str, target: &str) {
        self.call_edges
            .entry(caller.to_owned())
            .or_default()
            .insert(target.to_owned());
    }

    fn check_limits(&mut self) {
        for (name, value) in self.view.limits {
            if *value > self.ceiling(name) {
                self.error(
                    "definition limit exceeds deployment ceiling",
                    self.view.span,
                );
            }
        }
        let compiled_limits = self.compiled_limits();
        if self.view.kind == DefinitionKind::Agent
            && compiled_limits.elapsed_seconds <= compiled_limits.active_execution_seconds
        {
            self.diagnostic_error(
                "invalid_elapsed_limit",
                "elapsed_seconds must exceed active_execution_seconds",
                self.view.span,
            );
        }
    }

    fn ceiling(&self, name: &str) -> u64 {
        match name {
            "steps" => self.ceilings.steps,
            "model_turns_per_task" => self.ceilings.model_turns_per_task,
            "tool_calls_per_response" => self.ceilings.tool_calls_per_response,
            "parallel_branches" => self.ceilings.parallel_branches,
            "response_item_bytes" => self.ceilings.response_item_bytes,
            "active_execution_seconds" => self.ceilings.active_execution_seconds,
            "elapsed_seconds" => self.ceilings.elapsed_seconds,
            _ => 0,
        }
    }

    fn effective_limit(&self, name: &str) -> u64 {
        self.view
            .limits
            .get(name)
            .copied()
            .unwrap_or_else(|| self.ceiling(name))
    }

    fn compiled_limits(&self) -> Limits {
        Limits {
            steps: self.effective_limit("steps"),
            model_turns_per_task: self.effective_limit("model_turns_per_task"),
            tool_calls_per_response: self.effective_limit("tool_calls_per_response"),
            parallel_branches: self.effective_limit("parallel_branches"),
            response_item_bytes: self.effective_limit("response_item_bytes"),
            active_execution_seconds: self.effective_limit("active_execution_seconds"),
            elapsed_seconds: self.effective_limit("elapsed_seconds"),
        }
    }

    fn reject_recursive_calls(&mut self) {
        let mut visiting = BTreeSet::new();
        let mut visited = BTreeSet::new();
        let tasks = self.task_asts.keys().cloned().collect::<Vec<_>>();
        for task in tasks {
            self.visit_call_edges(&task, &mut visiting, &mut visited);
        }
    }

    fn visit_call_edges(
        &mut self,
        task: &str,
        visiting: &mut BTreeSet<String>,
        visited: &mut BTreeSet<String>,
    ) {
        if visited.contains(task) {
            return;
        }
        if !visiting.insert(task.to_owned()) {
            self.error("recursive call chain is not allowed", self.ast.span);
            return;
        }
        let children = self.call_edges.get(task).cloned().unwrap_or_default();
        for child in children {
            self.visit_call_edges(&child, visiting, visited);
        }
        visiting.remove(task);
        visited.insert(task.to_owned());
    }

    fn reject_unreachable_tasks(&mut self, entry: &str) {
        let mut reachable = BTreeSet::new();
        let mut pending = vec![entry.to_owned()];
        while let Some(task) = pending.pop() {
            if !reachable.insert(task.clone()) {
                continue;
            }
            if let Some(children) = self.reachability_edges.get(&task) {
                pending.extend(children.iter().cloned());
            }
        }
        let all_tasks = self.task_asts.keys().cloned().collect::<Vec<_>>();
        for task in all_tasks {
            if !reachable.contains(&task) {
                self.error("task is unreachable from definition entry", self.ast.span);
            }
        }
    }

    fn reject_reserved(&mut self, name: &str, span: Span) {
        if COMPILER_RESERVED_NAMES.contains(&name)
            || (self.view.kind == DefinitionKind::Agent && AGENT_RESERVED_WORDS.contains(&name))
        {
            self.error("reserved name is not allowed in definition source", span);
        }
    }

    fn error(&mut self, message: impl Into<String>, span: Span) {
        self.had_error = true;
        if self.remaining_diagnostics > 0 {
            self.remaining_diagnostics -= 1;
            self.diagnostics.push(Diagnostic::new(message, span));
        }
    }

    fn diagnostic_error(&mut self, code: &'static str, message: impl Into<String>, span: Span) {
        self.had_error = true;
        if self.remaining_diagnostics > 0 {
            self.remaining_diagnostics -= 1;
            self.diagnostics
                .push(Diagnostic::error(code, message, span));
        }
    }
}

fn nullable(ty: CompiledType) -> CompiledType {
    match ty {
        CompiledType::Optional(_) => ty,
        value => CompiledType::Optional(Box::new(value)),
    }
}

fn compile_context(context: ContextModeAst) -> ContextMode {
    match context {
        ContextModeAst::Legacy => ContextMode::Legacy,
        ContextModeAst::Isolated => ContextMode::Isolated,
        ContextModeAst::Kept => ContextMode::Kept,
    }
}

fn workflow_definition_hash(
    source: &str,
    dsl_version: u8,
    tool_bindings: &[CompiledToolBinding],
) -> Result<String, String> {
    #[derive(Serialize)]
    struct Identity<'a> {
        dsl_version: u8,
        source: &'a str,
        descriptors: BTreeMap<&'a str, serde_json::Value>,
    }

    let descriptors = tool_bindings
        .iter()
        .map(|binding| {
            (
                binding.qualified_name.as_str(),
                binding.descriptor.normalized_descriptor(),
            )
        })
        .collect();
    canonical_sha256(&Identity {
        dsl_version,
        source,
        descriptors,
    })
    .map_err(|error| error.to_string())
}

#[derive(Default)]
struct AgentHashMetadata {
    events: Vec<String>,
    model_roles: BTreeMap<String, ModelRole>,
    contexts: BTreeMap<String, ContextMode>,
}

fn agent_hash_metadata(
    events: &[String],
    entry: &CompiledCall,
    tasks: &BTreeMap<String, CompiledTask>,
) -> AgentHashMetadata {
    let mut metadata = AgentHashMetadata {
        events: events.to_vec(),
        ..AgentHashMetadata::default()
    };
    metadata.contexts.insert("entry".to_owned(), entry.context);
    for (task_name, task) in tasks {
        if let Some(role) = task.model_role {
            metadata.model_roles.insert(task_name.clone(), role);
        }
        for (outcome_name, outcome) in &task.outcomes {
            for (statement_index, statement) in outcome.statements.iter().enumerate() {
                let prefix = format!("{task_name}.{outcome_name}.{statement_index}");
                match statement {
                    CompiledStatement::Call { call, .. } => {
                        metadata
                            .contexts
                            .insert(format!("{prefix}.call"), call.context);
                    }
                    CompiledStatement::Parallel { calls } => {
                        for (branch_index, binding) in calls.iter().enumerate() {
                            metadata.contexts.insert(
                                format!("{prefix}.parallel.{branch_index}"),
                                binding.call.context,
                            );
                        }
                    }
                    CompiledStatement::Goto { call } => {
                        metadata
                            .contexts
                            .insert(format!("{prefix}.goto"), call.context);
                    }
                    CompiledStatement::Ask { .. }
                    | CompiledStatement::Done { .. }
                    | CompiledStatement::Fail { .. }
                    | CompiledStatement::CompleteGoal { .. }
                    | CompiledStatement::BlockGoal { .. } => {}
                }
            }
        }
    }
    metadata
}

fn agent_definition_hash(
    source: &str,
    dsl_version: u8,
    metadata: &AgentHashMetadata,
    tool_bindings: &[CompiledToolBinding],
) -> Result<String, String> {
    #[derive(Serialize)]
    struct Identity<'a> {
        dsl_version: u8,
        definition_kind: DefinitionKind,
        source: &'a str,
        events: &'a [String],
        model_roles: &'a BTreeMap<String, ModelRole>,
        contexts: &'a BTreeMap<String, ContextMode>,
        descriptors: BTreeMap<&'a str, serde_json::Value>,
    }

    let descriptors = tool_bindings
        .iter()
        .map(|binding| {
            (
                binding.qualified_name.as_str(),
                binding.descriptor.normalized_descriptor(),
            )
        })
        .collect();
    canonical_sha256(&Identity {
        dsl_version,
        definition_kind: DefinitionKind::Agent,
        source,
        events: &metadata.events,
        model_roles: &metadata.model_roles,
        contexts: &metadata.contexts,
        descriptors,
    })
    .map_err(|error| error.to_string())
}
