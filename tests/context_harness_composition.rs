#![cfg(feature = "test-support")]

// Focused tests and the cumulative gate share this one attribute-free source.
#[path = "support/slice4_harness_event_scenarios.rs"]
mod scenarios;
use scenarios::*;

macro_rules! context_scenario_test {
    ($test_name:ident, $scenario_name:ident) => {
        #[tokio::test]
        async fn $test_name() {
            $scenario_name().await;
        }
    };
}

context_scenario_test!(
    resolved_context_reaches_the_real_builtin_harness_envelope,
    scenario_resolved_context_reaches_the_real_builtin_harness_envelope
);
context_scenario_test!(
    builtin_and_acp_profiles_receive_the_same_production_context_bundle,
    scenario_builtin_and_acp_profiles_receive_the_same_production_context_bundle
);
context_scenario_test!(
    real_builtin_plugin_receives_context_bundle_through_dispatcher,
    scenario_real_builtin_plugin_receives_context_bundle_through_dispatcher
);
context_scenario_test!(
    real_acp_plugin_receives_context_bundle_through_dispatcher,
    scenario_real_acp_plugin_receives_context_bundle_through_dispatcher
);
context_scenario_test!(
    absent_or_expired_context_content_fails_before_plugin_invocation,
    scenario_absent_or_expired_context_content_fails_before_plugin_invocation
);
context_scenario_test!(
    digest_or_schema_invalid_loader_content_never_reaches_the_plugin,
    scenario_digest_or_schema_invalid_loader_content_never_reaches_the_plugin
);
context_scenario_test!(
    fixed_input_and_pinned_output_limits_fail_before_plugin_invocation,
    scenario_fixed_input_and_pinned_output_limits_fail_before_plugin_invocation
);
context_scenario_test!(
    sensitive_classification_and_pinned_output_limit_fail_before_plugin,
    scenario_sensitive_classification_and_pinned_output_limit_fail_before_plugin
);
context_scenario_test!(
    cancelling_a_stalled_context_loader_never_invokes_the_plugin,
    scenario_cancelling_a_stalled_context_loader_never_invokes_the_plugin
);
context_scenario_test!(
    concurrent_dispatcher_ticks_invoke_context_harness_once,
    scenario_concurrent_dispatcher_ticks_invoke_context_harness_once
);
context_scenario_test!(
    context_bundle_and_harness_envelope_are_never_durable,
    scenario_context_bundle_and_harness_envelope_are_never_durable
);
context_scenario_test!(
    sensitive_artifact_is_rejected_by_post_load_materialization,
    scenario_sensitive_artifact_is_rejected_by_post_load_materialization
);
context_scenario_test!(
    loader_error_detail_is_not_persisted_in_terminal_rows,
    scenario_loader_error_detail_is_not_persisted_in_terminal_rows
);
context_scenario_test!(
    pause_after_context_load_preserves_a_resumable_pre_accept_attempt,
    scenario_pause_after_context_load_preserves_a_resumable_pre_accept_attempt
);
context_scenario_test!(
    atomic_start_fence_keeps_paused_context_harness_prepared_until_resume,
    scenario_atomic_start_fence_keeps_paused_context_harness_prepared_until_resume
);
context_scenario_test!(
    context_from_a_foreign_connector_never_reaches_the_plugin,
    scenario_context_from_a_foreign_connector_never_reaches_the_plugin
);
