use std::collections::BTreeSet;
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;

use super::compile::{
    INPUT_CONTEXT_KEY, RULE_ID_ANNOTATION, UNCOMPARABLE_CONTEXT_KEY, capability_name, cedar_string,
    compile,
};
use super::input::{Argument, argument_at};
use super::{PolicyError, SessionPolicy};
use crate::{Capability, PolicyRevision, SessionId, ToolCatalogSnapshot};

#[derive(Clone, Debug)]
pub struct PolicyRequest {
    pub session: SessionId,
    pub qualified_name: String,
    pub descriptor_digest: String,
    pub capabilities: Vec<Capability>,
    pub arguments: serde_json::Value,
}
/// A decision and the revision of the policy that made it.
///
/// The revision is required so that whatever a call is stamped with names
/// the policy that authorized it. An authorizer that cannot name one must
/// not answer for a session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PolicyEvaluation {
    pub decision: PolicyDecision,
    pub policy_revision: PolicyRevision,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PolicyDecision {
    Allow,
    Forbid { rule_ids: Vec<String> },
    NeedsPermission,
}
#[async_trait]
pub trait SessionAuthorizer: Send + Sync {
    async fn authorize(&self, request: &PolicyRequest) -> Result<PolicyEvaluation, PolicyError>;
}
pub struct CedarAuthorizer {
    policy: cedar_policy::PolicySet,
    input_pointers: BTreeSet<String>,
}

pub struct PersistedAuthorizer {
    store: Arc<crate::PostgresStore>,
}

impl PersistedAuthorizer {
    #[must_use]
    pub const fn new(store: Arc<crate::PostgresStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl SessionAuthorizer for PersistedAuthorizer {
    async fn authorize(&self, request: &PolicyRequest) -> Result<PolicyEvaluation, PolicyError> {
        let (policy, revision, catalog) = self
            .store
            .current_policy_and_catalog(request.session.clone())
            .await
            .map_err(|error| PolicyError::Cedar(error.to_string()))?;
        Ok(PolicyEvaluation {
            decision: CedarAuthorizer::new(&policy, &catalog)?.decide(request)?,
            policy_revision: revision,
        })
    }
}
impl CedarAuthorizer {
    pub fn new(policy: &SessionPolicy, catalog: &ToolCatalogSnapshot) -> Result<Self, PolicyError> {
        let compiled = compile(policy, catalog)?;
        Ok(Self {
            policy: cedar_policy::PolicySet::from_str(&compiled.cedar)
                .map_err(|error| PolicyError::Cedar(error.to_string()))?,
            input_pointers: policy
                .rules
                .iter()
                .flat_map(|rule| rule.input.keys().cloned())
                .collect(),
        })
    }

    fn forbidding_rule_ids(&self, response: &cedar_policy::Response) -> Vec<String> {
        response
            .diagnostics()
            .reason()
            .filter_map(|id| self.policy.policy(id))
            .filter(|policy| policy.effect() == cedar_policy::Effect::Forbid)
            .filter_map(|policy| policy.annotation(RULE_ID_ANNOTATION).map(str::to_owned))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Decides one request against this policy. The policy is a value with
    /// no revision, so pairing the decision with one is the caller's job.
    pub fn decide(&self, request: &PolicyRequest) -> Result<PolicyDecision, PolicyError> {
        let cedar_error = |error: &dyn std::fmt::Display| PolicyError::Cedar(error.to_string());
        let identity = cedar_string(&format!(
            "{}#{}",
            request.qualified_name, request.descriptor_digest
        ));
        let principal = format!("Kiteframe::Session::\"{}\"", request.session.as_uuid())
            .parse()
            .map_err(|error: cedar_policy::ParseErrors| cedar_error(&error))?;
        let action = format!("Action::{identity}")
            .parse()
            .map_err(|error: cedar_policy::ParseErrors| cedar_error(&error))?;
        let resource = format!("Kiteframe::Tool::{identity}")
            .parse()
            .map_err(|error: cedar_policy::ParseErrors| cedar_error(&error))?;
        let capabilities = request
            .capabilities
            .iter()
            .map(capability_name)
            .collect::<Vec<_>>();
        let mut input = serde_json::Map::new();
        let mut uncomparable = Vec::new();
        for pointer in &self.input_pointers {
            match argument_at(&request.arguments, pointer) {
                Argument::Missing => {}
                Argument::Comparable(value) => {
                    input.insert(pointer.clone(), value.clone());
                }
                Argument::Uncomparable => uncomparable.push(pointer.as_str()),
            }
        }
        let context = serde_json::json!({
            "capabilities": capabilities,
            "tool": request.qualified_name,
            INPUT_CONTEXT_KEY: input,
            UNCOMPARABLE_CONTEXT_KEY: uncomparable,
        });
        let context = cedar_policy::Context::from_json_value(context, None)
            .map_err(|error| cedar_error(&error))?;
        let cedar_request = cedar_policy::Request::new(principal, action, resource, context, None)
            .map_err(|error| cedar_error(&error))?;
        let response = cedar_policy::Authorizer::new().is_authorized(
            &cedar_request,
            &self.policy,
            &cedar_policy::Entities::empty(),
        );
        if let Some(error) = response.diagnostics().errors().next() {
            return Err(cedar_error(error));
        }
        Ok(match response.decision() {
            cedar_policy::Decision::Allow => PolicyDecision::Allow,
            // Cedar names reasons for a deny only when a forbid matched. Any
            // reason is therefore a forbid, whether or not it carries a rule
            // id, and a forbid must never become a request a human can approve.
            cedar_policy::Decision::Deny if response.diagnostics().reason().next().is_some() => {
                PolicyDecision::Forbid {
                    rule_ids: self.forbidding_rule_ids(&response),
                }
            }
            cedar_policy::Decision::Deny => PolicyDecision::NeedsPermission,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> PolicyRequest {
        PolicyRequest {
            session: SessionId::new(uuid::Uuid::nil()),
            qualified_name: "docs/search".to_owned(),
            descriptor_digest: "digest".to_owned(),
            capabilities: vec![],
            arguments: serde_json::json!({}),
        }
    }

    fn hand_written(cedar: &str) -> CedarAuthorizer {
        CedarAuthorizer {
            policy: cedar_policy::PolicySet::from_str(cedar).expect("cedar"),
            input_pointers: BTreeSet::new(),
        }
    }

    #[test]
    fn forbid_without_a_rule_id_annotation_still_forbids() {
        let decision = hand_written("forbid(principal, action, resource);")
            .decide(&request())
            .expect("evaluate");
        assert_eq!(
            decision,
            PolicyDecision::Forbid { rule_ids: vec![] },
            "a human could approve a call that Cedar forbids"
        );
    }

    #[test]
    fn no_matching_policy_needs_permission() {
        let decision = hand_written("").decide(&request()).expect("evaluate");
        assert_eq!(decision, PolicyDecision::NeedsPermission);
    }
}
