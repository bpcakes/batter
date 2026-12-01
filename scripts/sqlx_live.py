#!/usr/bin/env python3
"""Require and execute every external PostgreSQL adapter contract.

This covers the owned-PostgreSQL adapter targets, the Runlimit adapter's
attempt runner over them, and the facade's cross-adapter exact-role grant
composition suite. Every case is named here, so a renamed, deleted or silently
ignored case fails the run instead of reducing the evidence.
"""

import os
from pathlib import Path
import re
import sys

from parallel_process import render_outcomes, run_parallel

ROOT = Path(__file__).resolve().parent.parent
TARGETS = {
    # Mutates a built-in function ACL in the dedicated admin database; keep
    # this target separate from other live sessions and restore the ACL.
    "profile_privileges_live": {
        "function_acl_restore_survives_fixture_drop_failure",
        "profiles_use_effective_role_function_permissions",
    },
    "atomic_live": {
        "pooled_query_helpers_preserve_macros_reuse_and_error_mapping",
        "pooled_query_acquisition_and_blocked_query_cancellation_preserve_ownership",
        "pooled_query_observed_output_survives_cleanup_cancellation",
        "decision_read_retires_after_success_failure_and_completion_poll_cancellation",
        "decision_read_runs_under_the_verified_profile_and_retires",
        "decision_read_interruptions_report_their_stage_and_retire",
        "decision_read_after_an_abandoned_raw_transaction_commits_and_sees_no_stale_rows",
        "decision_read_rechecks_target_rows_at_read_committed",
        "decision_read_requires_one_matching_field_for_a_named_decision",
        "decision_read_refuses_two_commands_and_runs_neither",
        "decision_read_reports_a_text_without_a_command",
        "decision_read_runs_custom_result_types_on_new_connections",
        "decision_read_describes_a_statement_prepared_elsewhere_on_its_own_connection",
        "decision_read_resolves_types_nested_in_arguments_between_parse_and_bind",
        "native_query_macros_preserve_scope_modes_and_statement_counts",
        "native_query_helpers_preserve_mapper_errors_and_refuse_closed_work",
        "fail_fast_rollback_acknowledgement_survives_caught_error_then_cancellation",
        "fail_fast_commit_failure_is_unconfirmed_and_cleanup_loss_never_submitted",
        "fail_fast_profile_checks_before_work_and_restores_rejected_changes",
        "fail_fast_replaced_transactions_never_become_known_rejections",
        "fail_fast_caught_validation_loss_keeps_first_cause",
        "fail_fast_abandoned_operation_never_claims_rollback",

        "fail_fast_scopes_have_no_per_operation_savepoint",
        "fail_fast_rejection_rolls_back_prior_writes_and_refuses_caught_success",
        "policy_abandoned_operation_cannot_be_caught_into_success",
        "policy_infers_errors_and_preserves_recovery_and_rejection",
        "policy_caught_loss_cannot_run_more_work_or_commit",
        "policy_recovery_loss_keeps_rejection_and_native_cause",
        "policy_completion_uncertainty_keeps_output_and_rejection",
        "policy_begin_failure_does_not_invoke_body",
        "policy_commit_uncertainty_survives_completion_poll_cancellation",

        "combined_validation_rejects_each_setting_and_recovers_local_changes",
        "combined_validation_rejects_role_and_schema_privilege_drift",
        "atomic_scope_statement_counts_include_recovery_and_completion",
        "profiled_scope_checks_external_schema_loss_before_work",
        "profiled_schema_lookup_remains_index_eligible",
        "inlined_declarations_read_back_exactly",
        "inlined_names_keep_their_boundaries_under_client_encodings",
        "transaction_profiles_distinguish_startup_defaults_session_settings_and_zero",
        "transaction_profiles_cover_pool_hooks_atomic_and_snapshot_work",
        "batched_profiles_preserve_large_declarations_and_statement_count",
        "profile_timeout_display_units_preserve_exact_milliseconds",
        "profile_observation_returns_its_session_facts_once",
        "profiled_pool_rejects_idle_set_role_revocation",
        "profiled_pool_rejects_idle_schema_usage_revocation",
        "profiled_pool_rejects_idle_parameter_set_revocation",
        "idle_acquisition_statement_count_is_bounded_with_custom_settings",
        "transaction_timeout_drift_poison_retains_cause_and_retires",
        "snapshot_timeout_drift_rejects_success_and_preserves_recovered_errors",
        "declared_idle_timeout_releases_server_locks_but_not_held_lease",
        "declared_transaction_timeout_bounds_multiple_short_statements",
        "owned_pool_replaces_hooks_and_restores_fast_acquisition_and_atomic_policy",
        "profile_setup_errors_redact_setting_and_role_values",
        "profiles_reject_declared_login_mismatch_before_application_work",
        "profile_after_connect_logging_redacts_setting_values",
        "profile_before_acquire_logging_redacts_setting_values",
        "mixed_case_profile_settings_preserve_values",
        "transaction_control_is_terminal",
        "application_and_library_operations_commit_together",
        "savepoint_errors_recover_without_partial_writes",
        "swallowed_sql_error_and_application_error_are_terminal",
        "deferred_commit_failure_is_unconfirmed_and_lost_session_never_submits",
        "unpolled_consuming_scopes_retire_the_owner",
        "cancelled_application_operation_and_snapshot_retire",
        "panicking_scope_retires_the_owner",
        "snapshot_is_coherent_read_only_and_normalized",
        "snapshot_transaction_control_never_returns_evidence",
        "commit_in_flight_cancellation_and_disconnect_are_uncertain",
        "lost_session_before_commit_never_submits_through_every_runner",
        "observed_transaction_change_outranks_profile_drift",
        "active_access_change_outranks_profile_drift",
        "validation_failure_after_released_recovery_never_submits",
        "rerun_runs_once_after_a_lost_session_and_keeps_first_evidence",
        "rerun_outcome_is_final_after_a_second_lost_session",
        "rerun_never_follows_rejection_unconfirmed_commit_or_transaction_change",
        "rerun_never_follows_a_body_that_committed_and_then_failed",
        "rerun_never_follows_a_rejection_after_loss_or_an_ended_budget",
        "body_commit_then_error_is_uncertain_and_keeps_the_native_cause",
        "swallowed_failure_after_body_commit_is_uncertain_and_alone_never_submitted",
        "released_runner_savepoint_with_open_transaction_stays_uncertain",
        "session_ended_before_recovery_never_submits",
        "rolled_past_operation_savepoint_stays_uncertain",
        "named_savepoint_release_is_noticed_only_by_the_runners_own_statement",
        "recreated_runner_savepoint_name_documents_the_boundary",
        "forged_prepared_statements_never_identify_a_committed_body",
        "shadowed_catalog_names_never_run_body_code_in_a_reading",
        "self_notification_after_body_commit_stays_uncertain",
        "notifications_from_other_sessions_keep_a_committed_body_uncertain",
        "rerun_follows_a_propagated_recovery_loss_after_an_operation_rejection",
        "rerun_never_follows_an_operation_rejection_returned_as_application",
        "rerun_never_follows_a_budget_ended_during_the_first_attempt",
        "snapshot_error_requires_original_guard",
        "runner_releases_only_acknowledged_outputs",
        "runner_uncertainty_retains_output_and_rejection",
        "runner_cannot_commit_after_caught_operation_cancellation",
        "caught_boundary_loss_retains_first_cause",
        "caught_recovery_failure_retains_poison_and_callback_rejection",
        "poisoned_scope_repeats_original_cause_without_invoking_work",
        "atomic_and_snapshot_completion_retire_session_state",
        "acquisition_resets_inherited_state_and_statement_cache",
        "failed_session_normalization_retires_instead_of_returning",
    },
    "migrations_live": {
        "migration_preserves_native_history_and_retires_checksum_failure",
        "interrupted_migration_retires_without_waiting_for_server_lock",
    },
    # Provisions its own schema and logins through BATTER_SQLX_ADMIN_URL.
    "managed_objects_live": {
        "managed_release_refuses_downgrades_and_revision_conflicts",
        "managed_release_waiting_older_writer_cannot_revert_newer_commit",
        "managed_release_legacy_adoption_requires_matching_baseline_and_is_atomic",
        "managed_release_missing_or_invalid_metadata_cannot_reset_the_fence",
        "managed_application_sql_publishes_owner_and_grants_atomically",
        "managed_application_refusal_rolls_back_objects_ledger_and_grants",
        "managed_application_cannot_change_definitions_ledger_or_public_policy",
        "managed_application_transaction_escape_is_unconfirmed",
        "managed_application_cancellation_retires_and_preserves_old_state",
        "managed_objects_apply_after_migrations_and_verify_within_policy",
        "managed_objects_reapply_is_idempotent_and_executes_no_ddl",
        "managed_objects_retire_signatures_with_dependent_triggers",
        "managed_objects_retirement_blocked_by_a_declared_trigger_changes_nothing",
        "managed_objects_public_execute_policy_is_applied_and_verified",
        "managed_objects_out_of_band_drift_is_reported_and_repaired",
        "managed_objects_missing_ledger_is_a_finding",
        "managed_objects_reject_undeclared_identities_and_foreign_ledgers",
        "managed_objects_disabled_trigger_is_drift_and_reenabled",
        "managed_objects_public_execute_from_another_grantor_fails_apply",
        "managed_objects_retirement_of_another_kind_is_left_alone",
        "managed_verifier_waits_for_apply_before_snapshot",
        "managed_verifier_holds_apply_until_inspection_ends",
        "managed_verifier_rejects_ledger_created_after_lock_attempt",
        "managed_verifier_rejects_misshapen_row_secured_and_inherited_ledgers",
        "managed_constraint_trigger_bootstraps_with_its_new_function",
        "managed_constraint_trigger_reapply_executes_no_ddl",
        "managed_constraint_trigger_source_change_recreates_it",
        "managed_constraint_trigger_from_a_migration_is_adopted",
        "managed_constraint_trigger_drift_is_reported_and_repaired",
        "managed_constraint_trigger_retires_before_its_routine",
        "managed_trigger_retirements_leave_the_other_trigger_kind_alone",
        "managed_trigger_kind_changes_converge_in_both_directions",
        "managed_constraint_trigger_and_its_new_body_commit_together",
        "managed_constraint_trigger_replaces_a_retired_parent_clone_in_one_apply",
        "managed_constraint_trigger_retirement_spares_a_concurrent_plain_replacement",
        "managed_trigger_retirement_spares_a_concurrent_constraint_replacement",
        "managed_triggers_converge_over_any_concurrent_holder",
        "managed_trigger_retirement_refuses_a_view_replaced_during_its_drop",
        "managed_trigger_retirement_refuses_a_foreign_table_replaced_during_its_drop",
        "managed_trigger_drops_precede_replacements_on_one_table",
        "managed_trigger_drops_precede_replacements_across_a_partition",
        "managed_trigger_drops_lock_partitioned_tables_before_their_partitions",
        "managed_trigger_retirements_lock_partitioned_tables_before_their_partitions",
        "managed_trigger_drops_wait_for_one_partition_at_a_time",
        "managed_trigger_retirements_wait_for_one_partition_at_a_time",
        "managed_trigger_lock_set_follows_a_partition_attached_during_its_wait",
        "managed_mixed_partition_trigger_changes_let_a_routed_writer_finish",
        "managed_trigger_lock_wait_honours_the_session_lock_timeout",
        "managed_trigger_locks_need_a_lock_privilege_on_a_delegated_table",
        "managed_trigger_locks_need_a_lock_privilege_on_a_separately_owned_partition",
        "managed_trigger_retirement_refuses_new_work_on_an_unlocked_table",
        "managed_trigger_retirement_refuses_new_work_needing_a_stronger_lock",
    },
    "postgres_live": {
        "blocked_cancellation_releases_capacity",
        "blocked_deadline_releases_capacity",
        "blocked_error_releases_capacity",
        "blocked_panic_releases_capacity",
        "blocked_outer_drop_releases_capacity",
        "repeated_interruptions_leave_independent_residual_sessions",
        "acknowledged_transactions_reuse_and_abandoned_transactions_retire",
        "verification_uses_one_read_only_snapshot_and_preserves_ledger_policy",
        "native_database_failure_retires_and_preserves_cause",
        "rejected_commit_preserves_native_cause_and_retires",
        "ordinary_return_control_retains_blocked_capacity",
    },
    "pool_ownership_live": {
        "command_query_closes_owned_pool",
        "startup_query_joins_before_pool_close",
        "invalid_slot_prevents_pool_construction",
        "duplicate_slot_prevents_second_pool",
        "native_options_and_maintenance_are_preserved",
        "authentication_error_keeps_pool_cleanup",
        "cancelled_acquisition_keeps_pool_cleanup",
        "later_application_error_keeps_pool_cleanup",
        "application_panic_keeps_pool_cleanup",
        "two_pools_close_after_dependents_in_lifo_order",
        "held_checkout_delays_successful_close",
        "held_checkout_timeout_is_not_success",
        "work_and_cleanup_failures_are_both_retained",
        "ownership_oracles_reject_missing_and_premature_cleanup",
    },
    # The Runlimit adapter's atomic attempt runner, including its one ordinary
    # case, which also needs no server beyond this target's own fixture.
    "attempts_live": {
        "rejection_commits_audit_and_failure_then_success_resets_only_retry_state",
        "native_busy_denial_invokes_neither_factory",
        "stale_claim_prevents_application_factory_and_session_writes",
        "application_error_rolls_back_audit_and_does_not_reset_reservation",
        "final_replay_rejection_after_password_verification_counts_as_failure",
        "verification_and_transaction_share_one_parent_deadline",
        "cancelled_verification_keeps_busy_lease_without_open_application_transaction",
        "acknowledged_commit_survives_observer_cancellation_at_publication",
        "claim_before_expiry_holds_authority_through_slow_transaction",
        "never_submitted_completion_is_observed_as_uncertain_without_replaying",
        "unconfirmed_commit_retains_provisional_output_without_replaying",
        "admission_and_completion_share_restricted_role_schema_and_rls_settings",
        "missing_authoritative_attempts_never_falls_back_to_public",
        "profile_drift_in_decision_prevents_committed_output",
        "wrong_login_profile_prevents_both_factories",
        "fallback_schemas_are_rejected_before_execution",
    },
    "grants_live": {
        "excessive_table_update_grant_options_and_shadow_schemas_are_rejected",
        "one_login_composes_both_adapters_with_its_own_application_objects",
        "native_public_delivery_is_accepted_only_where_the_application_permits_it",
        "removing_a_required_privilege_fails_the_native_operation_and_the_verifier",
        "authentication_attempts_admit_settle_and_clean_up_under_one_selection",
        "fixed_window_and_gcra_families_admit_deny_and_delete_only_their_own_stores",
        "intent_submission_records_duplicates_conflicts_and_rolls_back_in_both_scopes",
        "the_full_schema_snapshot_is_never_a_prerequisite_of_intent_submission",
        "scheduler_disabled_and_default_loop_supervisors_run_a_direct_workload",
        "promotion_catalog_disable_and_due_scheduled_dispatch_run_under_their_selections",
        "the_direct_job_worker_runs_every_selected_lifecycle_path",
        "maintained_limiters_clean_expired_rows_under_their_selections_until_drain",
        "maintenance_without_its_cleanup_selection_never_becomes_ready",
    },
    "verification_live": {
        "verification_temporary_namespace_requests_are_incomplete",
        "verification_public_relation_overrides_control_column_defaults",
        "verification_required_and_excess_authority_share_captured_snapshot",
        "verification_cross_schema_aliases_preserve_scope_and_exact_policy",
        "verification_idle_reset_has_one_expected_native_notice",
        "verification_checks_real_login_reachability_and_two_fixture_policies",
        "verification_cancellation_releases_one_slot_capacity",
        "verification_uses_one_snapshot_for_concurrent_acl_changes",
        "verification_keeps_many_declared_objects_set_oriented",
        "verification_uses_the_initial_authenticated_role",
        "verification_detects_createrole_admin_across_unusable_memberships",
        "verification_rejects_row_security_on_the_migration_ledger",
        "verification_preserves_separate_caller_raw_transactions",
        "verification_occupied_pool_acquisition_preserves_caller_transaction",
        "verification_normalizes_abandoned_pooled_raw_transactions",
        "verification_ledger_ddl_before_lock_is_observed",
        "verification_ledger_ddl_after_lock_waits_for_snapshot",
        "verification_catalog_resolution_preserves_serving_state",
        "verification_ledger_descendant_truncate_waits_for_snapshot",
        "verification_late_ledger_attachment_cannot_supply_snapshot_rows",
        "verification_checks_mixed_case_builtin_parameter_names",
        "verification_rejects_oversized_parameter_acl_catalog",
        "verification_rejects_oversized_parameter_name",
        "verification_required_privileges_follow_current_inheritance",
        "verification_discovery_checks_unlisted_objects_and_exact_overrides",
        "verification_distinguishes_hidden_parameters_from_missing_objects",
        "verification_reserved_custom_parameter_requirement",
        "verification_discovery_dependent_types_follow_native_acl",
        "protected_sqlx_ledger_checks_exact_shape_and_nonprefix_subset",
        "protected_schema_checks_all_definers_and_exact_stored_search_path",
        "protected_exact_role_rejects_set_reachable_ownership",
        "protected_sqlx_absent_lock_cannot_admit_late_ledger",
        "protected_sqlx_history_rejects_post_snapshot_name_replacement",
        "protected_sqlx_name_replacement_is_not_mistaken_for_locked_ledger",
        "protected_sqlx_guards_reject_rls_inheritance_and_overflow",
        "protected_sqlx_late_attachment_cannot_supply_snapshot_rows",
    },
}


# Targets outside the owned-PostgreSQL adapter and the exact features they need.
PACKAGES = {
    "grants_live": ("batter", ["--features", "runledger,runlimit-postgres"]),
    "attempts_live": ("batter-runlimit", ["--features", "postgres"]),
}

# Targets whose ordinary cases also belong to their exact inventory.
INCLUDE_ORDINARY = frozenset({"attempts_live"})


def command(target):
    package, features = PACKAGES.get(target, ("batter-sqlx", []))
    command = ["cargo", "test", "-p", package, *features]
    if target == "verification_live":
        command += ["--features", "test-support"]
    return command + ["--test", target, "--locked", "--"]


def selection(target):
    return "--include-ignored" if target in INCLUDE_ORDINARY else "--ignored"


def invoke(target, arguments):
    outcome, = run_parallel([command(target) + arguments], timeout=180,
                            output_limit=1024 * 1024, cwd=ROOT)
    render_outcomes([f"sqlx-live:{target}"], [outcome])
    return outcome


def complete_inventory(output, cases):
    names = set(re.findall(rb"^(?:[a-z_]+::)*([a-z_]+): test$", output, re.MULTILINE))
    return names == {case.encode() for case in cases}


def complete_execution(output, cases):
    completed = set(re.findall(rb"^test (?:[a-z_]+::)*([a-z_]+) \.\.\. ok$", output, re.MULTILINE))
    summary = (f"test result: ok. {len(cases)} passed; 0 failed; 0 ignored; "
               "0 measured; 0 filtered out;").encode()
    return completed == {case.encode() for case in cases} and summary in output


def main():
    missing = [name for name in ("DATABASE_URL", "BATTER_SQLX_AUTH_ACCEPT_URL",
                                 "BATTER_SQLX_ADMIN_URL")
               if not os.environ.get(name)]
    if missing:
        print(("missing live PostgreSQL prerequisites: " + ", ".join(missing) +
               "; provide an ordinary disposable database and a known-good "
               "password-authenticated endpoint plus a PostgreSQL superuser "
               "connection to a dedicated disposable cluster"), file=sys.stderr)
        return 1
    for target, cases in TARGETS.items():
        inventory = invoke(target, [selection(target), "--list", "--format", "terse"])
        if not inventory.ok or not complete_inventory(inventory.stdout, cases):
            print(f"live case inventory mismatch: {target}", file=sys.stderr)
            return 1
        outcome = invoke(target, [selection(target), "--test-threads=1", "--nocapture"])
        if not outcome.ok or not complete_execution(outcome.stdout, cases):
            print(f"incomplete or failed live PostgreSQL evidence: {target}", file=sys.stderr)
            return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
