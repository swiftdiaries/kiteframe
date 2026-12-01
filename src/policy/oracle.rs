use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::input::{Argument, argument_at};
use super::{
    OneOfPrimitive, PolicyDecision, PolicyEffect, PolicyError, PolicyRequest, PolicyRule,
    PolicyTarget, Primitive, SessionPolicy,
};
use crate::ToolCatalogSnapshot;

/// The reference model of a session policy, evaluated directly over the
/// typed rules.
///
/// Cedar is what enforces policy. This evaluator exists so a differential
/// test can hold the compiler and `CedarAuthorizer` to the same semantics,
/// and it is compiled only for tests so nothing can enforce with it.
pub struct TypedAuthorizer {
    policy: SessionPolicy,
    tool_digests: BTreeMap<String, String>,
}
impl TypedAuthorizer {
    pub fn new(policy: SessionPolicy, catalog: &ToolCatalogSnapshot) -> Result<Self, PolicyError> {
        policy.validate(catalog)?;
        let tool_digests = catalog
            .tools()
            .iter()
            .map(|(name, tool)| (name.clone(), tool.descriptor_digest().to_owned()))
            .collect();
        Ok(Self {
            policy,
            tool_digests,
        })
    }

    fn applies(&self, rule: &PolicyRule, request: &PolicyRequest) -> bool {
        self.target_applies(rule, request)
            && input_matches(rule.effect, &rule.input, &request.arguments)
    }

    fn target_applies(&self, rule: &PolicyRule, request: &PolicyRequest) -> bool {
        match &rule.target {
            PolicyTarget::Tool { names } => {
                names.contains(&request.qualified_name)
                    && (rule.effect == PolicyEffect::Forbid
                        || self.tool_digests.get(&request.qualified_name)
                            == Some(&request.descriptor_digest))
            }
            PolicyTarget::Capability { names } => match rule.effect {
                PolicyEffect::Forbid => request
                    .capabilities
                    .iter()
                    .any(|capability| names.contains(capability)),
                PolicyEffect::Permit => {
                    !request.capabilities.is_empty()
                        && request
                            .capabilities
                            .iter()
                            .all(|capability| names.contains(capability))
                }
            },
        }
    }
}
impl TypedAuthorizer {
    pub fn decide(&self, request: &PolicyRequest) -> PolicyDecision {
        let mut permits = false;
        let mut forbids = BTreeSet::new();
        for rule in &self.policy.rules {
            if self.applies(rule, request) {
                match rule.effect {
                    PolicyEffect::Permit => permits = true,
                    PolicyEffect::Forbid => {
                        forbids.insert(rule.rule_id.clone());
                    }
                }
            }
        }
        if !forbids.is_empty() {
            PolicyDecision::Forbid {
                rule_ids: forbids.into_iter().collect(),
            }
        } else if permits {
            PolicyDecision::Allow
        } else {
            PolicyDecision::NeedsPermission
        }
    }
}

fn input_matches(
    effect: PolicyEffect,
    input: &BTreeMap<String, OneOfPrimitive>,
    arguments: &Value,
) -> bool {
    input.iter().all(
        |(pointer, allowed)| match (effect, argument_at(arguments, pointer)) {
            (PolicyEffect::Forbid, Argument::Missing | Argument::Uncomparable) => true,
            (PolicyEffect::Permit, Argument::Missing) => allowed.0.contains(&Primitive::Null),
            (PolicyEffect::Permit, Argument::Uncomparable) => false,
            (_, Argument::Comparable(value)) => {
                allowed.0.iter().any(|primitive| equals(primitive, value))
            }
        },
    )
}

fn equals(primitive: &Primitive, value: &Value) -> bool {
    match primitive {
        Primitive::String(expected) => value.as_str() == Some(expected),
        Primitive::Integer(expected) => value.as_i64() == Some(*expected),
        Primitive::Boolean(expected) => value.as_bool() == Some(*expected),
        Primitive::Number(_) | Primitive::Null => false,
    }
}
