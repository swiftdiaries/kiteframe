#[path = "support/slice4_proof.rs"]
mod slice4_proof;

use slice4_proof::{
    BindingCursorFingerprint, CommandFingerprint, DownstreamStateFingerprint, GoalFingerprint,
    RuntimeSnapshotFingerprint, Slice4StateFingerprint, TaskFingerprint, expected_isolation_marker,
    required_database_url_from, required_isolation_token_from,
    validate_isolated_database_properties,
};

#[test]
fn cumulative_proof_requires_a_database_url() {
    let error = required_database_url_from(None).expect_err("missing database must fail closed");

    assert_eq!(
        error.to_string(),
        "DATABASE_URL must target a fresh PostgreSQL 16 database"
    );
}

#[test]
fn fingerprint_query_is_available_to_database_backed_suites() {
    let _ = slice4_proof::fingerprint_slice4_state;
    let _ = slice4_proof::verify_isolated_database_pre_migration;
    let _ = slice4_proof::ISOLATED_DATABASE_TOKEN_ENV;
    let _ = slice4_proof::DownstreamFingerprintQuery::new;
}

#[test]
fn cumulative_proof_rejects_direct_database_execution_without_an_isolation_token() {
    let error = required_isolation_token_from(None)
        .expect_err("a direct DATABASE_URL invocation must not count as isolated proof");

    assert_eq!(
        error.to_string(),
        "KITEFRAME_ISOLATED_DATABASE_TOKEN is required for the live proof"
    );
}

#[test]
fn cumulative_proof_rejects_a_non_isolated_database_marker() {
    let error = validate_isolated_database_properties(160014, 0, "shared-database", "issued-token")
        .expect_err("a non-helper marker must not count as isolated proof");

    assert_eq!(error.to_string(), "isolated database marker is invalid");
}

#[test]
fn cumulative_proof_rejects_a_database_with_preexisting_user_tables() {
    let token = "issued-token";
    let error =
        validate_isolated_database_properties(160014, 1, &expected_isolation_marker(token), token)
            .expect_err("migrated or shared databases must not count as fresh proof");

    assert_eq!(
        error.to_string(),
        "isolated PostgreSQL database is not fresh"
    );
}

#[test]
#[should_panic(expected = "slice4 state fingerprint mismatch")]
fn fingerprint_self_test_catches_a_wrong_task_revision() {
    let expected = fingerprint(7);
    let actual = fingerprint(8);

    assert_eq!(actual, expected, "slice4 state fingerprint mismatch");
}

fn fingerprint(task_revision: u64) -> Slice4StateFingerprint {
    Slice4StateFingerprint {
        goal: GoalFingerprint {
            phase: "active".to_owned(),
            revision: 0,
            current_blocker_id: None,
        },
        runtime_snapshot: RuntimeSnapshotFingerprint {
            task_revision,
            snapshot_digest: "snapshot-digest".to_owned(),
        },
        binding_cursor: Some(BindingCursorFingerprint {
            connector_id: "connector".to_owned(),
            configuration_version: 1,
            binding_id: "events".to_owned(),
            last_cursor: 0,
        }),
        delivery: None,
        waits: Vec::new(),
        commands: vec![CommandFingerprint {
            id: uuid::Uuid::nil(),
            runtime_key: "root/wait".to_owned(),
            command_kind: "wait_for_event".to_owned(),
            state: "pending".to_owned(),
            revision: 0,
        }],
        task: TaskFingerprint {
            state: "running".to_owned(),
            operational_status: "waiting_for_event".to_owned(),
            revision: task_revision,
        },
        transitions: Vec::new(),
        event_dispatch: DownstreamStateFingerprint::NotMigrated,
        context_reservations: DownstreamStateFingerprint::NotMigrated,
        context_results: DownstreamStateFingerprint::NotMigrated,
    }
}
