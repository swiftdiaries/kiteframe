#![cfg(feature = "test-support")]

// Focused tests and the cumulative gate share this one attribute-free source.
#[path = "support/slice4_event_recovery_scenarios.rs"]
mod scenarios;
use scenarios::*;

#[test]
fn durable_event_wait_migration_pins_configuration_cursor_and_one_task_command() {
    scenarios::durable_event_wait_migration_pins_configuration_cursor_and_one_task_command();
}
#[test]
fn durable_event_dispatch_migration_pins_delivery_identity_binding_and_one_way_state() {
    scenarios::durable_event_dispatch_migration_pins_delivery_identity_binding_and_one_way_state();
}

macro_rules! event_recovery_scenario_test {
    ($test_name:ident, $scenario_name:ident) => {
        #[tokio::test]
        async fn $test_name() {
            $scenario_name().await;
        }
    };
}

event_recovery_scenario_test!(
    accepted_event_dispatch_cannot_be_deleted_from_recovery,
    scenario_accepted_event_dispatch_cannot_be_deleted_from_recovery
);
event_recovery_scenario_test!(
    accepted_delivery_survives_a_process_boundary_before_reservation,
    scenario_accepted_delivery_survives_a_process_boundary_before_reservation
);
event_recovery_scenario_test!(
    recovery_drains_an_unmatched_dispatch_before_a_later_matchable_delivery,
    scenario_recovery_drains_an_unmatched_dispatch_before_a_later_matchable_delivery
);
event_recovery_scenario_test!(
    durable_wait_ignores_history_then_resumes_its_expected_task_revision_once,
    scenario_durable_wait_ignores_history_then_resumes_its_expected_task_revision_once
);
event_recovery_scenario_test!(
    duplicate_delivery_loser_preserves_one_accepted_audit_and_one_task_transition,
    scenario_duplicate_delivery_loser_preserves_one_accepted_audit_and_one_task_transition
);
event_recovery_scenario_test!(
    concurrent_wait_registration_and_delivery_reservation_finish_without_double_match,
    scenario_concurrent_wait_registration_and_delivery_reservation_finish_without_double_match
);
event_recovery_scenario_test!(
    conflicting_delivery_reuse_remains_an_audit_conflict_without_another_transition,
    scenario_conflicting_delivery_reuse_remains_an_audit_conflict_without_another_transition
);
event_recovery_scenario_test!(
    semantic_delivery_identity_keeps_distinct_deliveries_distinct_across_recovery,
    scenario_semantic_delivery_identity_keeps_distinct_deliveries_distinct_across_recovery
);
event_recovery_scenario_test!(
    restart_after_each_durable_event_boundary_recovers_one_existing_match_without_replay,
    scenario_restart_after_each_durable_event_boundary_recovers_one_existing_match_without_replay
);
event_recovery_scenario_test!(stale_matched_wait_after_pause_resume_is_terminal_without_a_current_revision_transition, scenario_stale_matched_wait_after_pause_resume_is_terminal_without_a_current_revision_transition);
event_recovery_scenario_test!(
    paused_matched_wait_is_fenced_without_waiting_for_a_resume,
    scenario_paused_matched_wait_is_fenced_without_waiting_for_a_resume
);
event_recovery_scenario_test!(
    stale_transition_cannot_mutate_its_reserved_wait_or_fence,
    scenario_stale_transition_cannot_mutate_its_reserved_wait_or_fence
);
event_recovery_scenario_test!(
    reservation_trigger_rejects_pins_that_do_not_equal_the_matched_wait,
    scenario_reservation_trigger_rejects_pins_that_do_not_equal_the_matched_wait
);
event_recovery_scenario_test!(
    cancellation_after_reservation_wins_without_task_advancement_and_audits_late_event,
    scenario_cancellation_after_reservation_wins_without_task_advancement_and_audits_late_event
);
event_recovery_scenario_test!(
    session_closed_after_reservation_audits_the_event_late,
    scenario_session_closed_after_reservation_audits_the_event_late
);
event_recovery_scenario_test!(
    recovery_audits_a_match_stuck_behind_a_closed_session,
    scenario_recovery_audits_a_match_stuck_behind_a_closed_session
);
event_recovery_scenario_test!(
    startup_recovery_passes_bad_event_rows_and_reaches_later_good_rows,
    scenario_startup_recovery_passes_bad_event_rows_and_reaches_later_good_rows
);
event_recovery_scenario_test!(
    startup_event_recovery_reports_a_database_failure,
    scenario_startup_event_recovery_reports_a_database_failure
);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_closed_after_the_claim_audits_the_event_late() {
    scenario_session_closed_after_the_claim_audits_the_event_late().await;
}
event_recovery_scenario_test!(
    a_foreign_event_binding_is_as_good_as_absent,
    scenario_a_foreign_event_binding_is_as_good_as_absent
);
event_recovery_scenario_test!(
    a_foreign_duplicate_binding_leaves_the_owner_selection_unambiguous,
    scenario_a_foreign_duplicate_binding_leaves_the_owner_selection_unambiguous
);
event_recovery_scenario_test!(
    a_wait_pinned_to_a_foreign_connector_never_matches,
    scenario_a_wait_pinned_to_a_foreign_connector_never_matches
);
event_recovery_scenario_test!(
    a_match_from_a_foreign_connector_ends_stale_without_advancing_the_task,
    scenario_a_match_from_a_foreign_connector_ends_stale_without_advancing_the_task
);
event_recovery_scenario_test!(
    a_match_from_a_foreign_connector_is_not_audited_on_a_closed_session,
    scenario_a_match_from_a_foreign_connector_is_not_audited_on_a_closed_session
);
