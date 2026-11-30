"""Run the explicit reference probes with prerequisites and a wall-clock bound."""

import re
import sys

from parallel_process import run_parallel

# Entries executed against the explicitly selected disposable PostgreSQL endpoints.
DATABASE_CASES = frozenset({
    "production_root_registers_provider_worker",
    "metrics_export_command_worker_and_shutdown",
    "metrics_collector_failure_preserves_results",
    "provider_effect_crash_and_restart",
    "provider_effect_outcome_contracts",
    "retirement_preserves_history_and_disables_old_catalog",
    "retirement_rejects_wrong_identity",
    "retirement_rejects_hidden_sessions",
    "retirement_observes_late_enqueue",
    "retirement_rejects_prepared_enqueue",
    "retirement_retains_commit_error_through_readback_cancellation",
    "retirement_retains_lost_commit_acknowledgement",
    "native_initialization_without_queue_writes",
    "native_in_flight_finishes_after_drain",
    "native_owner_drop_retains_settlement",
    "native_business_failure_preserves_process",
    "native_unjoined_callback_blocks_dependency_cleanup",
    "protected_startup_schema_sigterm",
    "protected_startup_schema_sigint",
    "protected_startup_waiter_loss",
    "protected_startup_owner_loss",
    "configured_command_root_bounds",
    "configured_pool_capacity_and_acquire_timeout",
    "configured_startup_pool_close_before_lease",
    "configured_worker_concurrency",
    "fixture_abandoned_producer_failure_retained",
    "fixture_assertion_and_script_failures_retained",
    "fixture_autovacuum_retains_lease",
    "fixture_body_and_cleanup_failures_retained",
    "fixture_cancelled_creation_retains_producers",
    "fixture_close_order_and_resumable_wait",
    "fixture_detached_sessions_retained",
    "fixture_distinct_deferred_and_consuming_failures",
    "fixture_driver_error_closes_admin_pools",
    "fixture_finish_preserves_body_failure",
    "fixture_foreign_template_rejected",
    "fixture_handled_pool_error_retained",
    "fixture_lease_database_mismatch_retained",
    "fixture_login_cancelled_waiter_retains_pools",
    "fixture_login_pools_distinguish_principals",
    "fixture_login_rejection_retained",
    "fixture_login_session_policy_failure_retained",
    "fixture_observer_failure_preserves_body",
    "fixture_one_slot_lock_operation",
    "fixture_partial_acquisition_and_panic",
    "fixture_pending_body_keeps_diagnostics",
    "fixture_pending_completion_recovers",
    "fixture_pool_error_is_pending_cleanup",
    "fixture_premature_shared_close_recovers",
    "fixture_replacement_before_first_attempt",
    "fixture_restricted_observer_sees_other_role",
    "fixture_retry_during_active_attempts",
    "fixture_retry_during_active_attempts_multithread",
    "fixture_role_cleanup_after_assertion",
    "fixture_runtime_loss_exposes_native_drop",
    "fixture_session_observer_failure_resumes",
    "fixture_shared_harness_admission",
    "fixture_shared_retry_and_close",
    "fixture_startup_is_not_a_connection_fence",
    "fixture_template_observation_recovers",
    "fixture_template_reuse_and_isolation",
    "fixture_waiter_loss_keeps_cleanup_driven",
    "fixture_wrong_server_retains_lease",
    "initialized_schema_upgrade",
    "lease_cleanup_defer_and_drop",
    "migrations_and_transactional_enqueue",
    "reference_delivery_command_and_reconciliation",
    "reference_delivery_lost_session_is_not_committed",
    "reference_delivery_replayed_key_lost_session_speaks_for_the_attempt",
    "isolated_durable_execution_and_shutdown",
})
# Offline signal controls use a withheld synthetic handshake, not a database query.
SYNTHETIC_ACQUISITION_CASES = frozenset({
    "protected_startup_acquisition_sigterm",
    "protected_startup_acquisition_sigint",
})
# Offline controls launching the signal fixture and production executable.
EXECUTABLE_CASES = frozenset({
    "protected_startup_executable_sigterm",
    "protected_startup_executable_sigint",
})
# Private child dispatch entry: inert under ordinary discovery, never a probe.
DISPATCH_CASES = frozenset({"child_fixture"})
CLASSES = (DATABASE_CASES, SYNTHETIC_ACQUISITION_CASES, EXECUTABLE_CASES, DISPATCH_CASES)
CASES = frozenset().union(*CLASSES)
if sum(len(cases) for cases in CLASSES) != len(CASES):
    raise RuntimeError("reference live case classes must be disjoint")

# The live inventory includes the opt-in metrics export cases, so the probe target
# and both executables are built with that feature. Unconfigured runs stay silent.
FEATURES = ["--features", "metrics-export"]
COMMAND = ["cargo", "test", "-p", "batter-example-reference-service", *FEATURES, "--test", "reference_live",
           "--locked"]
# Build both executables with the invoking toolchain before any executable control runs.
BINARY_COMMAND = ["cargo", "build", "-p", "batter-example-reference-service", *FEATURES, "--bins", "--locked"]
SESSION_CASE = "retirement::session::tests::maintenance_session_replacement_is_refused"
SESSION_COMMAND = ["cargo", "test", "-p", "batter-example-reference-service", "--lib", "--locked",
                   SESSION_CASE, "--", "--exact", "--include-ignored"]
STATE_CASE = "delivery::worker::state::live_tests::provider_state_lock_and_retry_boundaries"
STATE_COMMAND = ["cargo", "test", "-p", "batter-example-reference-service", "--lib", "--locked",
                 STATE_CASE, "--", "--exact", "--include-ignored"]


def complete_session_execution(output):
    return complete_named_execution(output, SESSION_CASE)


def complete_named_execution(output, case):
    return (output.count(f"test {case} ... ok") == 1
            and re.search(r"^test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured; \d+ filtered out;", output, re.MULTILINE) is not None)


def complete_inventory(output):
    return set(re.findall(r"^([a-z_]+): test$", output, re.MULTILINE)) == CASES


def complete_execution(output):
    executed = re.findall(r"^test ([a-z_]+) \.\.\. ok$", output, re.MULTILINE)
    return (len(executed) == len(CASES) and set(executed) == CASES
            and re.search(rf"^test result: ok\. {len(CASES)} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;", output, re.MULTILINE) is not None)


def announcement():
    return (f"PostgreSQL 18 prerequisite passed; executing {len(CASES)} required cases "
            f"({len(DATABASE_CASES)} live database probes, {len(SYNTHETIC_ACQUISITION_CASES)} offline "
            f"synthetic-acquisition signal controls, {len(EXECUTABLE_CASES)} offline executable-"
            f"composition signal controls and {len(DISPATCH_CASES)} private child dispatch entry).")


def run(command, timeout):
    # Reuse the repository's existing Unix process owner for timeout, capture,
    # signal escalation and group reaping. A watchdog exit is failed evidence.
    return run_parallel([command], timeout=timeout, output_limit=4 * 1024 * 1024,
                        retain_tail=True)[0]


def main():
    # The native executable uses the same Rust validator and SQLx credentials as
    # fixture acquisition. Python only owns process budgets and exact inventory.
    check = run(["cargo", "run", "--quiet", "-p", "batter-example-reference-service",
                 "--example", "reference_preflight", "--locked"], timeout=300)
    if not check.ok or check.stdout.strip() != b"reference-preflight:ok":
        print(check.output, file=sys.stderr)
        sys.exit("Native PostgreSQL preflight failed; no fixtures were started.")
    binary = run(BINARY_COMMAND, timeout=600)
    if not binary.ok:
        print(binary.output, file=sys.stderr)
        sys.exit("Reference process-fixture build failed; no live cases were started.")
    inventory = run(COMMAND + ["--", "--list"], timeout=300)
    if not inventory.ok or not complete_inventory(inventory.stdout.decode("utf-8", errors="replace")):
        print(inventory.output, file=sys.stderr)
        sys.exit("Live probe inventory failed: required live cases and offline signal controls must all compile and exist.")
    print(announcement(), flush=True)
    result = run(COMMAND + ["--", "--include-ignored", "--test-threads=1"], timeout=300)
    print(result.output, end="")
    if not result.ok or not complete_execution(result.stdout.decode("utf-8", errors="replace")):
        sys.exit("Live probes did not all execute successfully.")
    session = run(SESSION_COMMAND, timeout=180)
    print(session.output, end="")
    if not session.ok or not complete_session_execution(session.stdout.decode("utf-8", errors="replace")):
        sys.exit("Maintenance session replacement probe did not execute successfully.")
    state = run(STATE_COMMAND, timeout=180)
    print(state.output, end="")
    if not state.ok or not complete_named_execution(state.stdout.decode("utf-8", errors="replace"), STATE_CASE):
        sys.exit("Provider state boundary probe did not execute successfully.")


if __name__ == "__main__":
    main()
