use std::collections::{BTreeSet, HashMap};
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;

use super::compile::{
    INPUT_CONTEXT_KEY, RULE_ID_ANNOTATION, UNCOMPARABLE_CONTEXT_KEY, capability_name, cedar_string,
    compile,
};
use super::input::{Argument, argument_at};
use super::{PolicyError, SessionPolicy};
use crate::{Capability, PolicyRevision, SessionId, ToolCatalogSnapshot};
use kiteframe_dsl::CatalogEpochId;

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

/// What a compiled policy was built from. A session's compiled Cedar
/// depends on both: tool permits bind the descriptor digests of the catalog
/// they were compiled against.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PolicyGeneration {
    pub revision: PolicyRevision,
    pub catalog_epoch: CatalogEpochId,
}

struct CompiledGeneration {
    generation: PolicyGeneration,
    authorizer: CedarAuthorizer,
}

/// Sessions whose compiled policy is kept. Past this the cache is emptied
/// and refills on demand; an entry is only ever a saved recompile.
const MAX_COMPILED_SESSIONS: usize = 1024;

/// Authorizes against the session policy in the store.
///
/// Each evaluation pins one generation: the revision it reports and the
/// compiled policy it decides with come from the same store snapshot. The
/// compiled policy of a session is reused until that session's policy
/// revision or catalog epoch moves.
pub struct PersistedAuthorizer {
    store: Arc<crate::PostgresStore>,
    compiled: Mutex<HashMap<SessionId, Arc<CompiledGeneration>>>,
}

impl PersistedAuthorizer {
    #[must_use]
    pub fn new(store: Arc<crate::PostgresStore>) -> Self {
        Self {
            store,
            compiled: Mutex::new(HashMap::new()),
        }
    }

    async fn pinned(&self, session: &SessionId) -> Result<Arc<CompiledGeneration>, PolicyError> {
        let store_error = |error: crate::StoreError| PolicyError::Cedar(error.to_string());
        let cached = self.compiled().get(session).cloned();
        let (policy, revision, catalog) = match cached {
            Some(cached) => {
                match self
                    .store
                    .policy_and_catalog_unless_current(session.clone(), &cached.generation)
                    .await
                    .map_err(store_error)?
                {
                    None => return Ok(cached),
                    Some(loaded) => loaded,
                }
            }
            None => self
                .store
                .current_policy_and_catalog(session.clone())
                .await
                .map_err(store_error)?,
        };
        let compiled = Arc::new(CompiledGeneration {
            generation: PolicyGeneration {
                revision,
                catalog_epoch: catalog.epoch_id().clone(),
            },
            authorizer: CedarAuthorizer::new(&policy, &catalog)?,
        });
        let mut cache = self.compiled();
        if cache.len() >= MAX_COMPILED_SESSIONS && !cache.contains_key(session) {
            cache.clear();
        }
        cache.insert(session.clone(), compiled.clone());
        Ok(compiled)
    }

    /// The lock is never held across an await, and a panic while holding it
    /// cannot leave the map half-written, so a poisoned lock is still usable.
    fn compiled(&self) -> MutexGuard<'_, HashMap<SessionId, Arc<CompiledGeneration>>> {
        self.compiled.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl SessionAuthorizer for PersistedAuthorizer {
    async fn authorize(&self, request: &PolicyRequest) -> Result<PolicyEvaluation, PolicyError> {
        let pinned = self.pinned(&request.session).await?;
        Ok(PolicyEvaluation {
            decision: pinned.authorizer.decide(request)?,
            policy_revision: pinned.generation.revision,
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
