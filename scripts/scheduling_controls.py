"""Discovery, partitioning and completion evidence for isolated unittest shards."""

import json
from pathlib import Path
import sys
import unittest

from parallel_process import render_outcomes, run_parallel

MARKER = "CONTROL_RESULT "
# Scheduling hints only; these never alter a test's deadline or assertions.
SLOW_CONTROLS = {
    "test_cargo_runs_each_selected_target_once_and_retains_a_failing_shard": 10,
    "test_default_selection_includes_doctests_but_not_benches": 7,
    "test_event_comparisons_detect_budget_violations_without_local_master": 7,
    "test_check_failure_is_not_reported_as_success": 6,
    "test_executable_only_restore_in_checkout_and_linked_worktree": 5,
    "test_ci_suites_cover_the_local_gate_exactly_once": 4,
    "test_warm_cache_preserves_disabled_imports_and_rejects_false_negatives": 3,
    "test_cached_package_build_rejects_broken_replacement_with_old_mtime": 3,
    "test_complete_verification_runs_checks_without_work_state": 3,
    "test_import_ceiling_still_blocks_growth": 3,
    "test_inherited_overage_cannot_grow": 3,
    "test_missing_event_bases_do_not_fall_back_to_a_passing_comparison": 2,
    "test_new_branch_push_accepts_zero_before": 2,
    "test_new_untracked_source_cannot_exceed_budget": 2,
    "test_checksum_mismatch_does_not_build_or_publish": 2,
    "test_absent_or_partial_readiness_times_out_without_signal": 2,
    "test_missing_record_has_a_native_startup_deadline": 5,
    "test_escaped_pipe_deadline_keeps_checkpoints": 3.2,
    "test_unobserved_exit_is_reported_without_an_unbounded_wait": 0.4,
    "test_stdout_eof_is_not_process_exit": 0.3,
    "test_build_timeout_persists_partial_logs_and_classification": 0.3,
    "test_descendant_pipe_is_contained_by_the_owned_group": 0.3,
    "test_replay_timeout_is_retained_and_cannot_reject_a_mutant": 3,
    "test_timeout_retains_output_and_reaps": 3,
    "test_delayed_start_still_reaches_the_success_checkpoint": 1,
    "test_sigint_during_cleanup_preserves_deadline_evidence_and_resources": 0.8,
}


def cases(suite):
    for test in suite:
        if isinstance(test, unittest.TestSuite):
            yield from cases(test)
        else:
            yield test


def partition(suite, count):
    tests = list(cases(suite))
    ids = [test.id() for test in tests]
    if not tests or len(ids) != len(set(ids)) or not 1 <= count <= 4:
        raise ValueError("shards require unique nonempty discovery and 1..4 workers")
    shards, loads = [[] for _ in range(count)], [0.0] * count
    for test in sorted(tests, key=lambda t: (-SLOW_CONTROLS.get(t.id().split('.')[-1], 0.1),
                                           t.id())):
        index = min(range(count), key=loads.__getitem__)
        shards[index].append(test)
        loads[index] += SLOW_CONTROLS.get(test.id().split('.')[-1], 0.1)
    return shards


class RecordedResult(unittest.TextTestResult):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.executed = []

    def startTest(self, test):
        self.executed.append(test.id())
        super().startTest(test)


def run_shard(tests, *, allow_skips=False):
    result = unittest.TextTestRunner(verbosity=2, resultclass=RecordedResult).run(
        unittest.TestSuite(tests))
    success = result.wasSuccessful() and (allow_skips or not result.skipped)
    print(MARKER + json.dumps({"tests": sorted(result.executed), "successful": success}),
          flush=True)
    return 0 if success else 1


def completed(outcome, expected):
    if not outcome.ok:
        return False
    records = [line[len(MARKER):] for line in outcome.stdout.decode("utf-8", errors="replace")
               .splitlines() if line.startswith(MARKER)]
    try:
        return len(records) == 1 and json.loads(records[0]) == {
            "tests": sorted(test.id() for test in expected), "successful": True,
        }
    except (ValueError, TypeError):
        return False


def run_shards(suite, *, binary, count, shard=None):
    shards = partition(suite, count)
    if shard is not None:
        return run_shard(shards[shard])
    script = Path(__file__).with_name("test_scheduling_process.py")
    command = [sys.executable, str(script)]
    if binary is not None:
        command.extend(["--binary", str(binary)])
    # Keep bounded settlement below the existing independent 60-second backstop.
    return execute_shards(command, shards, timeout=45, output_limit=128 * 1024)


def execute_shards(command, shards, *, timeout, output_limit):
    count = len(shards)
    commands = [[*command, "--jobs", str(count), "--shard", str(index)] for index in range(count)]
    outcomes = run_parallel(commands, timeout=timeout, output_limit=output_limit,
                            grace=5, reap_allowance=1)
    render_outcomes([f"controls-{index}" for index in range(count)], outcomes)
    valid = len(outcomes) == len(shards) and all(
        completed(outcome, tests) for outcome, tests in zip(outcomes, shards))
    if not valid:
        print("Controls failed or returned incomplete shard evidence.", file=sys.stderr)
    return 0 if valid else 1
