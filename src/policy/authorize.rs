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
use crate::{
    Capability, CatalogEpochId, PolicyRevision, SessionId, StoreError, ToolCatalogSnapshot,
};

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

/// The store reads `PersistedAuthorizer` makes. Each read returns a
/// session's policy, its revision, and its catalog from one snapshot, so the
/// three always belong to one generation.
#[async_trait]
pub trait PolicyStore: Send + Sync {
    async fn current_policy_and_catalog(
        &self,
        session: SessionId,
    ) -> Result<(SessionPolicy, PolicyRevision, ToolCatalogSnapshot), StoreError>;

    /// `current_policy_and_catalog`, or `None` when the session is still at
    /// the `known` generation.
    async fn policy_and_catalog_unless_current(
        &self,
        session: SessionId,
        known: &PolicyGeneration,
    ) -> Result<Option<(SessionPolicy, PolicyRevision, ToolCatalogSnapshot)>, StoreError>;
}

/// `Self::` names the inherent store methods, which take precedence over
/// this impl's, so these calls do not recurse.
#[async_trait]
impl PolicyStore for crate::PostgresStore {
    async fn current_policy_and_catalog(
        &self,
        session: SessionId,
    ) -> Result<(SessionPolicy, PolicyRevision, ToolCatalogSnapshot), StoreError> {
        Self::current_policy_and_catalog(self, session).await
    }

    async fn policy_and_catalog_unless_current(
        &self,
        session: SessionId,
        known: &PolicyGeneration,
    ) -> Result<Option<(SessionPolicy, PolicyRevision, ToolCatalogSnapshot)>, StoreError> {
        Self::policy_and_catalog_unless_current(self, session, known).await
    }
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
    store: Arc<dyn PolicyStore>,
    compiled: Mutex<HashMap<SessionId, Arc<CompiledGeneration>>>,
}

impl PersistedAuthorizer {
    #[must_use]
    pub fn new(store: Arc<dyn PolicyStore>) -> Self {
        Self {
            store,
            compiled: Mutex::new(HashMap::new()),
        }
    }

    async fn pinned(&self, session: &SessionId) -> Result<Arc<CompiledGeneration>, PolicyError> {
        let cached = self.compiled().get(session).cloned();
        let (policy, revision, catalog) = match cached {
            Some(cached) => {
                match self
                    .store
                    .policy_and_catalog_unless_current(session.clone(), &cached.generation)
                    .await?
                {
                    None => return Ok(cached),
                    Some(loaded) => loaded,
                }
            }
            None => {
                self.store
                    .current_policy_and_catalog(session.clone())
                    .await?
            }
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

    /// Serves one session's current generation, or `SessionNotFound` when
    /// it holds none.
    struct FakePolicyStore(Mutex<Option<(SessionPolicy, PolicyRevision, ToolCatalogSnapshot)>>);

    impl FakePolicyStore {
        fn set(&self, policy: SessionPolicy, revision: u64, catalog: &ToolCatalogSnapshot) {
            *self.0.lock().unwrap() =
                Some((policy, PolicyRevision::new(revision), catalog.clone()));
        }
    }

    #[async_trait]
    impl PolicyStore for FakePolicyStore {
        async fn current_policy_and_catalog(
            &self,
            _session: SessionId,
        ) -> Result<(SessionPolicy, PolicyRevision, ToolCatalogSnapshot), StoreError> {
            self.0
                .lock()
                .unwrap()
                .clone()
                .ok_or(StoreError::SessionNotFound)
        }

        async fn policy_and_catalog_unless_current(
            &self,
            session: SessionId,
            known: &PolicyGeneration,
        ) -> Result<Option<(SessionPolicy, PolicyRevision, ToolCatalogSnapshot)>, StoreError>
        {
            let current = self.current_policy_and_catalog(session).await?;
            Ok(
                (current.1 != known.revision || current.2.epoch_id() != &known.catalog_epoch)
                    .then_some(current),
            )
        }
    }

    fn catalog(session: &SessionId, description: &str) -> ToolCatalogSnapshot {
        let tool = crate::CatalogTool::new(
            "docs/search",
            "docs",
            description,
            crate::ClosedSchema::object("input", Default::default()),
            crate::ClosedSchema::object("output", Default::default()),
            BTreeSet::new(),
            crate::EffectKind::ReadOnly,
            crate::RecoverySupport::NotRequired,
        )
        .unwrap();
        ToolCatalogSnapshot::new(session.clone(), uuid::Uuid::now_v7(), [tool]).unwrap()
    }

    fn search_policy(effect: crate::PolicyEffect) -> SessionPolicy {
        SessionPolicy {
            version: 1,
            rules: vec![crate::PolicyRule {
                rule_id: "search".to_owned(),
                effect,
                target: crate::PolicyTarget::Tool {
                    names: BTreeSet::from(["docs/search".to_owned()]),
                },
                input: std::collections::BTreeMap::new(),
            }],
        }
    }

    fn search(catalog: &ToolCatalogSnapshot) -> PolicyRequest {
        PolicyRequest {
            session: catalog.session_id().clone(),
            qualified_name: "docs/search".to_owned(),
            descriptor_digest: catalog.tools()["docs/search"]
                .descriptor_digest()
                .to_owned(),
            capabilities: vec![],
            arguments: serde_json::json!({}),
        }
    }

    async fn evaluate(
        authorizer: &PersistedAuthorizer,
        request: &PolicyRequest,
    ) -> (PolicyDecision, u64) {
        let evaluation = authorizer.authorize(request).await.unwrap();
        (evaluation.decision, evaluation.policy_revision.get())
    }

    #[tokio::test]
    async fn persisted_authorizer_recompiles_when_the_revision_or_catalog_moves() {
        use crate::PolicyEffect::{Forbid, Permit};
        let session = SessionId::new(uuid::Uuid::now_v7());
        let first = catalog(&session, "first");
        let store = Arc::new(FakePolicyStore(Mutex::new(None)));
        store.set(search_policy(Permit), 1, &first);
        let authorizer = PersistedAuthorizer::new(store.clone());

        assert_eq!(
            evaluate(&authorizer, &search(&first)).await,
            (PolicyDecision::Allow, 1)
        );
        assert_eq!(
            evaluate(&authorizer, &search(&first)).await,
            (PolicyDecision::Allow, 1)
        );

        store.set(search_policy(Forbid), 2, &first);
        assert_eq!(
            evaluate(&authorizer, &search(&first)).await,
            (
                PolicyDecision::Forbid {
                    rule_ids: vec!["search".to_owned()]
                },
                2
            ),
            "a cached policy outlived its revision"
        );

        // A permit binds the descriptor digest it was compiled against, so
        // only a recompile against the new catalog allows the new digest.
        store.set(search_policy(Permit), 3, &first);
        assert_eq!(
            evaluate(&authorizer, &search(&first)).await,
            (PolicyDecision::Allow, 3)
        );
        let second = catalog(&session, "second");
        store.set(search_policy(Permit), 3, &second);
        assert_eq!(
            evaluate(&authorizer, &search(&second)).await,
            (PolicyDecision::Allow, 3),
            "a cached policy outlived its catalog epoch"
        );
    }

    #[tokio::test]
    async fn persisted_authorizer_reports_a_store_failure_as_a_store_error() {
        let session = SessionId::new(uuid::Uuid::now_v7());
        let authorizer = PersistedAuthorizer::new(Arc::new(FakePolicyStore(Mutex::new(None))));

        let error = authorizer
            .authorize(&search(&catalog(&session, "search")))
            .await
            .unwrap_err();

        assert!(
            matches!(error, PolicyError::Store(StoreError::SessionNotFound)),
            "{error:?}"
        );
    }
}
