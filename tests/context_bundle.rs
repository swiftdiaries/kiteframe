use kiteframe::harness::{
    HarnessInvocationId, HarnessInvocationRequest, HarnessProfileId, HarnessRequestEnvelope,
};
use kiteframe::{
    AgentCommandId, ClosedSchema, ContextArtifactContent, ContextBundle, ContextBundleArtifact,
    ContextBundleError, ContextBundleLimits, ContextTruncation, GoalProjection,
    HarnessStructuralLimits, InvokeHarness, canonical_sha256,
};
use kiteframe_dsl::ModelRole;

#[tokio::test]
async fn default_context_loader_fails_closed_without_storage_authority() {
    use kiteframe::{
        ContextArtifactContentLoader, ContextArtifactLoaderError, DenyContextArtifactContentLoader,
    };
    let reference = kiteframe::ingress::OpaqueStorageReference::new("context/opaque-only").unwrap();
    assert!(matches!(
        DenyContextArtifactContentLoader
            .load(reference, kiteframe::MAX_CONTEXT_BUNDLE_INPUT_BYTES)
            .await,
        Err(ContextArtifactLoaderError::Unavailable)
    ));
}
use serde_json::json;
use uuid::Uuid;

fn artifact(
    schema: ClosedSchema,
    content: ContextArtifactContent,
    complete_digest: String,
) -> ContextBundleArtifact {
    ContextBundleArtifact {
        artifact_id: Uuid::now_v7(),
        evidence_type: "review.thread.v1".to_owned(),
        classification: "internal".to_owned(),
        schema,
        complete_digest,
        content,
    }
}

#[test]
fn approved_text_truncation_is_utf8_safe_and_carries_the_complete_digest() {
    let content = ContextArtifactContent::Text("start-😀-middle-😀-end".repeat(16));
    let complete_digest = canonical_sha256(&content).unwrap();
    let bundle = ContextBundle::materialize(
        artifact(ClosedSchema::string(), content, complete_digest.clone()),
        ContextBundleLimits {
            max_input_bytes: 16_384,
            max_output_bytes: 512,
        },
        ContextTruncation::ApprovedText,
    )
    .expect("approved text can be bounded");
    let ContextArtifactContent::Text(text) = &bundle.artifacts[0].content else {
        panic!("expected bounded text");
    };
    assert!(text.starts_with("start-"));
    assert!(text.ends_with("-end"));
    assert!(text.contains("[truncated; completeDigest="));
    assert!(text.contains(&complete_digest));
    assert!(bundle.byte_len().unwrap() <= 512);
}

#[test]
fn json_projection_is_valid_against_the_closed_schema_and_never_byte_sliced() {
    let value =
        json!([{"id": 1, "text": "one"}, {"id": 2, "text": "two"}, {"id": 3, "text": "three"}]);
    let schema = ClosedSchema::array(ClosedSchema::object(
        "review rows",
        [
            ("id".to_owned(), ClosedSchema::integer()),
            ("text".to_owned(), ClosedSchema::string()),
        ]
        .into_iter()
        .collect(),
    ));
    let content = ContextArtifactContent::Json(value);
    let bundle_artifact = artifact(
        schema.clone(),
        content.clone(),
        canonical_sha256(&content).unwrap(),
    );
    let full = ContextBundle::materialize(
        bundle_artifact.clone(),
        ContextBundleLimits {
            max_input_bytes: 16_384,
            max_output_bytes: 16_384,
        },
        ContextTruncation::Forbidden,
    )
    .unwrap();
    let bundle = ContextBundle::materialize(
        bundle_artifact,
        ContextBundleLimits {
            max_input_bytes: 16_384,
            max_output_bytes: full.byte_len().unwrap() - 20,
        },
        ContextTruncation::SchemaProjection,
    )
    .expect("schema-aware array projection fits");
    let ContextArtifactContent::Json(projected) = &bundle.artifacts[0].content else {
        panic!("expected projected JSON");
    };
    schema.validate(projected).unwrap();
    assert!(projected.as_array().unwrap().len() < 3);
    assert!(bundle.byte_len().unwrap() < full.byte_len().unwrap());
}

#[test]
fn expired_digest_mismatch_and_unapproved_or_complete_oversize_content_fail_closed() {
    let content = ContextArtifactContent::Text("x".repeat(1024));
    let artifact = artifact(
        ClosedSchema::string(),
        content.clone(),
        canonical_sha256(&content).unwrap(),
    );
    for policy in [
        ContextTruncation::Forbidden,
        ContextTruncation::CompleteEvidence,
    ] {
        assert!(matches!(
            ContextBundle::materialize(
                artifact.clone(),
                ContextBundleLimits {
                    max_input_bytes: 16_384,
                    max_output_bytes: 512,
                },
                policy,
            ),
            Err(ContextBundleError::ContextTooLarge)
        ));
    }
    let mut wrong_digest = artifact;
    wrong_digest.complete_digest = "a".repeat(64);
    assert!(matches!(
        ContextBundle::materialize(
            wrong_digest,
            ContextBundleLimits {
                max_input_bytes: 16_384,
                max_output_bytes: 4_096,
            },
            ContextTruncation::ApprovedText,
        ),
        Err(ContextBundleError::DigestMismatch)
    ));
}

#[test]
fn materialization_rejects_input_above_its_kernel_only_boundary() {
    let content = ContextArtifactContent::Text("x".repeat(128));
    assert!(matches!(
        ContextBundle::materialize(
            artifact(
                ClosedSchema::string(),
                content.clone(),
                canonical_sha256(&content).unwrap(),
            ),
            ContextBundleLimits {
                max_input_bytes: 16,
                max_output_bytes: 4_096,
            },
            ContextTruncation::CompleteEvidence,
        ),
        Err(ContextBundleError::ContextTooLarge)
    ));
}

#[test]
fn materialization_rejects_sensitive_structured_content() {
    let content = ContextArtifactContent::Json(json!({"accessToken": "not-for-harness"}));
    assert!(matches!(
        ContextBundle::materialize(
            artifact(
                ClosedSchema::object(
                    "sensitive",
                    [("accessToken".to_owned(), ClosedSchema::string())]
                        .into_iter()
                        .collect(),
                ),
                content.clone(),
                canonical_sha256(&content).unwrap(),
            ),
            ContextBundleLimits {
                max_input_bytes: 16_384,
                max_output_bytes: 4_096,
            },
            ContextTruncation::CompleteEvidence,
        ),
        Err(ContextBundleError::SensitiveContent)
    ));
}

#[test]
fn harness_envelope_exposes_only_the_bounded_bundle_not_connector_capabilities() {
    let content = ContextArtifactContent::Text("bounded review context".to_owned());
    let bundle = ContextBundle::materialize(
        artifact(
            ClosedSchema::string(),
            content.clone(),
            canonical_sha256(&content).unwrap(),
        ),
        ContextBundleLimits {
            max_input_bytes: 16_384,
            max_output_bytes: 4_096,
        },
        ContextTruncation::CompleteEvidence,
    )
    .unwrap();
    let envelope = HarnessRequestEnvelope::new(HarnessInvocationRequest {
        invocation_id: HarnessInvocationId::new(Uuid::now_v7()),
        command_id: AgentCommandId::new(Uuid::now_v7()),
        command_revision: 0,
        profile_id: HarnessProfileId::new("context-bundle-test").unwrap(),
        workspace: "/workspace".into(),
        payload: InvokeHarness {
            role: ModelRole::Reasoning,
            prompt: "review".to_owned(),
            goal: GoalProjection {
                objective: "review".to_owned(),
                success: vec![],
                constraints: vec![],
                blocked_when: vec![],
            },
            input: json!({}),
            input_schema: ClosedSchema::object("input", Default::default()),
            result_schema: ClosedSchema::object("result", Default::default()),
            tools: vec![],
            projected_history: vec![],
            limits: HarnessStructuralLimits {
                model_turns_remaining: 1,
                tool_calls_per_response: 1,
                response_item_bytes: 1_024,
                active_execution_millis_remaining: 1_000,
            },
        },
        payload_digest: "sha256:payload".to_owned(),
    })
    .with_context_bundle(bundle);
    envelope.validate().unwrap();
    let wire = serde_json::to_string(&envelope).unwrap();
    assert!(wire.contains("contextBundle"));
    assert!(!wire.contains("connectorId"));
    assert!(!wire.contains("storageReference"));
    assert!(!wire.contains("credential"));
}

#[test]
fn builtin_codex_and_deepseek_profiles_receive_the_same_bounded_context_wire_shape() {
    let content = ContextArtifactContent::Text("bounded recovery context".to_owned());
    let bundle = ContextBundle::materialize(
        artifact(
            ClosedSchema::string(),
            content.clone(),
            canonical_sha256(&content).unwrap(),
        ),
        ContextBundleLimits {
            max_input_bytes: 16_384,
            max_output_bytes: 4_096,
        },
        ContextTruncation::CompleteEvidence,
    )
    .unwrap();
    let invocation = HarnessInvocationRequest {
        invocation_id: HarnessInvocationId::new(Uuid::now_v7()),
        command_id: AgentCommandId::new(Uuid::now_v7()),
        command_revision: 0,
        profile_id: HarnessProfileId::new("builtin-v1-test").unwrap(),
        workspace: "/workspace".into(),
        payload: InvokeHarness {
            role: ModelRole::Reasoning,
            prompt: "review".to_owned(),
            goal: GoalProjection {
                objective: "review".to_owned(),
                success: vec![],
                constraints: vec![],
                blocked_when: vec![],
            },
            input: json!({}),
            input_schema: ClosedSchema::object("input", Default::default()),
            result_schema: ClosedSchema::object("result", Default::default()),
            tools: vec![],
            projected_history: vec![],
            limits: HarnessStructuralLimits {
                model_turns_remaining: 1,
                tool_calls_per_response: 1,
                response_item_bytes: 1_024,
                active_execution_millis_remaining: 1_000,
            },
        },
        payload_digest: "sha256:payload".to_owned(),
    };
    let mut envelopes = Vec::new();
    for profile_id in ["builtin-v1-test", "codex-acp-v1", "deepseek-harness-acp-v1"] {
        let mut envelope =
            HarnessRequestEnvelope::new(invocation.clone()).with_context_bundle(bundle.clone());
        envelope.profile_id = HarnessProfileId::new(profile_id).unwrap();
        envelope.invocation.profile_id = envelope.profile_id.clone();
        envelopes.push(serde_json::to_value(envelope).unwrap()["contextBundle"].clone());
    }
    assert!(envelopes.windows(2).all(|pair| pair[0] == pair[1]));
}
