use std::collections::BTreeMap;

use serde::Serialize;

use crate::hash::canonical_sha256;

use super::super::{
    CompiledAgent, CompiledType, DefinitionKind, Diagnostic, GoalCondition, Limits,
    PersistentAgentAst, SourceFile, Span, TypeAst,
};
use super::MAX_DIAGNOSTICS;

const MAX_GOAL_CONDITIONS: usize = 32;
const MIN_WAKE_SECONDS: u64 = 60;
const MAX_WAKE_SECONDS: u64 = 86_400;
const MIN_ELAPSED_SECONDS: u64 = 60;
/// Applies even when the deployment sets no ceiling, so a deadline always fits a timestamp.
const MAX_ELAPSED_SECONDS: u64 = 365 * 86_400;

/// Applies the publish rules that need no more syntax: types, counts, ranges and ceilings.
pub(super) fn compile(
    source: &str,
    file: &SourceFile,
    agent: &PersistentAgentAst,
    ceilings: &Limits,
) -> Result<CompiledAgent, Vec<Diagnostic>> {
    let mut diagnostics = Vec::new();
    let mut error = |code: &'static str, message: String, span: Span| {
        if diagnostics.len() < MAX_DIAGNOSTICS {
            diagnostics.push(Diagnostic::error(code, message, span));
        }
    };

    for record in &file.records {
        error(
            "unsupported_type_declaration",
            "an agent without `->` does not use type declarations".to_owned(),
            record.span,
        );
    }

    let mut inputs = BTreeMap::new();
    for field in &agent.inputs {
        let Some(ty) = input_type(&field.ty) else {
            error(
                "unsupported_input_type",
                format!(
                    "input `{}` must be string, integer, number or boolean, optionally in a list or optional",
                    field.name
                ),
                field.span,
            );
            continue;
        };
        if inputs.insert(field.name.clone(), ty).is_some() {
            error(
                "duplicate_agent_input",
                format!("input `{}` is duplicated", field.name),
                field.span,
            );
        }
    }

    if agent.goal.is_empty() || agent.goal.len() > MAX_GOAL_CONDITIONS {
        error(
            "goal_condition_count",
            format!("goal must have 1 to {MAX_GOAL_CONDITIONS} conditions"),
            agent.span,
        );
    }

    let wake = agent.wake_every;
    if !(MIN_WAKE_SECONDS..=MAX_WAKE_SECONDS).contains(&wake.seconds) {
        error(
            "wake_out_of_range",
            "`wake every` must be from 1m to 24h".to_owned(),
            wake.span,
        );
    }

    let elapsed = agent.elapsed;
    let max_elapsed = ceilings.elapsed_seconds.min(MAX_ELAPSED_SECONDS);
    if !(MIN_ELAPSED_SECONDS..=max_elapsed).contains(&elapsed.seconds) {
        error(
            "elapsed_out_of_range",
            format!("`elapsed` must be from 1m to the ceiling of {max_elapsed} seconds"),
            elapsed.span,
        );
    }

    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }

    let definition_hash = definition_hash(source).map_err(|message| {
        vec![Diagnostic::error(
            "compiler_error",
            message,
            Span {
                start: 0,
                end: source.len(),
            },
        )]
    })?;
    Ok(CompiledAgent {
        dsl_version: CompiledAgent::DSL_VERSION,
        name: agent.name.clone(),
        source: source.to_owned(),
        definition_hash,
        inputs,
        goal: agent
            .goal
            .iter()
            .map(|condition| {
                (
                    condition.name.clone(),
                    GoalCondition {
                        evidence_type: condition.evidence_type.clone(),
                    },
                )
            })
            .collect(),
        wake_every_seconds: wake.seconds,
        elapsed_seconds: elapsed.seconds,
    })
}

fn input_type(ty: &TypeAst) -> Option<CompiledType> {
    Some(match ty {
        TypeAst::String => CompiledType::String,
        TypeAst::Integer => CompiledType::Integer,
        TypeAst::Number => CompiledType::Number,
        TypeAst::Boolean => CompiledType::Boolean,
        TypeAst::Optional(inner) => CompiledType::Optional(Box::new(input_type(inner)?)),
        TypeAst::List(inner) => CompiledType::List(Box::new(input_type(inner)?)),
        TypeAst::Named(_) => return None,
    })
}

/// Every compiled field is a function of the source, so the identity is the source and its form.
fn definition_hash(source: &str) -> Result<String, String> {
    #[derive(Serialize)]
    struct Identity<'a> {
        dsl_version: u8,
        definition_kind: DefinitionKind,
        source: &'a str,
    }

    canonical_sha256(&Identity {
        dsl_version: CompiledAgent::DSL_VERSION,
        definition_kind: DefinitionKind::Agent,
        source,
    })
    .map_err(|error| error.to_string())
}
