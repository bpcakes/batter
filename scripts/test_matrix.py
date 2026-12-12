#!/usr/bin/env python3
"""Run selected parts of the locked verification matrix."""

import argparse
import os
from pathlib import Path
import sys
from time import monotonic

from cargo_test_shards import test_shards
from parallel_process import render_outcomes, run_parallel

ROOT = Path(__file__).resolve().parent.parent
CORE_CHECK = ["cargo", "check", "-p", "batter-core", "--lib", "--no-default-features", "--locked"]
FACADE_CHECK = ["cargo", "check", "-p", "batter", "--lib", "--no-default-features", "--locked"]
CORE_TESTS = ["cargo", "test", "-p", "batter-core", "--no-default-features", "--lib", "--tests", "--locked"]
# The standalone outbound leaf without its `operation` bridge, so without batter-core.
OUTBOUND_CHECK = ["cargo", "check", "-p", "batter-outbound-http", "--lib", "--no-default-features", "--locked"]
OUTBOUND_TESTS = ["cargo", "test", "-p", "batter-outbound-http", "--no-default-features", "--locked"]
# Every batter-outbound-http test build also compiles its dev-only reqwest features
# (gzip, http2). The facade example's tests do not activate those
# dev-dependencies, so this executes the transport without that test client.
OUTBOUND_SHIPPED_EXAMPLE = ["cargo", "test", "-p", "batter", "--no-default-features", "--features",
                            "outbound-http", "--example", "outbound_exchange", "--locked"]
# The `flags`-only build that declared-mode consumers select: no store, no HTTP
# or job integration, so none of those optional packages may be required.
# `test-support` adds no package; it only builds the `TestFlags` targets.
FLAGS_DECLARED = ["cargo", "test", "-p", "batter-flags", "--no-default-features", "--features",
                  "test-support", "--locked"]
# The store and the operator command with their own default features; their
# live suites stay ignored.
FLAGS_DEFAULT = ["cargo", "test", "-p", "batter-flags-postgres", "-p", "batter-flags-cli", "--locked"]
# The catalog crate alone, without `serde`: the all-features workspace run
# unifies `serde` on and would hide an unconditional use of it.
FLAGS_CORE_BARE = ["cargo", "test", "-p", "batter-flags-core", "--no-default-features", "--locked"]
FLAGS_GRAPH = [sys.executable, "scripts/check_flags_workspace.py"]
FLAGS_CONTROLS = [sys.executable, "-m", "unittest", "discover", "-s", "scripts",
                  "-p", "test_flags_workspace.py", "-v"]
# The workspace run enables at-rest's `test-support`, which the facade never
# does, so this builds its public API test against the API consumers receive.
AT_REST_TESTS = ["cargo", "test", "-p", "batter-at-rest", "--no-default-features", "--locked"]
WORKSPACE_TESTS = ["cargo", "test", "--workspace", "--all-features", "--all-targets", "--locked"]
# A clean developer shell must not hide ambient-state dependencies in tests.
HOSTILE_CONFIGURATION = ["env", "PGDATA=/unused-configuration-fixture", "PGUSER=parent-fixture",
                         "PGPASSWORD=parent-secret-marker", "cargo", "test", "-p",
                         "batter-example-reference-service", "--test", "configuration", "--locked"]
# Canonical adapter future bounds must also hold with optimized layouts.
FUTURE_SIZE_RELEASE = ["cargo", "test", "-p", "batter-sqlx", "-p", "batter-runlimit", "--features",
                       "batter-runlimit/memory,batter-runlimit/postgres", "--release",
                       "--test", "future_size", "--locked"]
DOC_TESTS = ["cargo", "test", "--workspace", "--all-features", "--doc", "--locked"]
RUNNER_TESTS = [sys.executable, "-m", "unittest", "discover", "-s", "scripts",
                "-p", "test_parallel_process.py", "-v"]
SMOKE_TESTS = [sys.executable, "scripts/test_smoke_postgres.py", "-v"]
HTTP_SMOKE_CONTROLS = [sys.executable, "-m", "unittest", "discover", "-s", "scripts",
                       "-p", "test_smoke_http.py", "-v"]
REFERENCE_RUNNER_TESTS = [sys.executable, "-m", "unittest", "discover", "-s", "scripts",
                          "-p", "test_reference_live.py", "-v"]
SQLX_RUNNER_TESTS = [sys.executable, "-m", "unittest", "discover", "-s", "scripts",
                     "-p", "test_sqlx_live.py", "-v"]
RUNLIMIT_FEATURES = [sys.executable, "scripts/check_runlimit_features.py"]
RUNLEDGER_GRAPH = [sys.executable, "scripts/check_runledger_workspace.py"]
RUNLEDGER_CONTROLS = [sys.executable, "-m", "unittest", "discover", "-s", "scripts",
                      "-p", "test_runledger_workspace.py", "-v"]
RUNLEDGER_CONSUMER = [sys.executable, "scripts/check_runledger_consumer.py"]
RUNLEDGER_TOOL_CONTROLS = [sys.executable, "-m", "unittest", "discover", "-s", "scripts",
                          "-p", "test_runledger_tools.py", "-v"]
RUNLIMIT_CONSUMER = [sys.executable, "scripts/check_runlimit_consumer.py"]
SINGLE_FACADE_CONSUMER = [sys.executable, "scripts/check_single_facade_consumer.py"]
SINGLE_FACADE_CONTROLS = [sys.executable, "-m", "unittest", "discover", "-s", "scripts",
                          "-p", "test_single_facade_consumer.py", "-v"]
RUNLIMIT_CONSUMER_CONTROLS = [sys.executable, "-m", "unittest", "discover", "-s", "scripts",
                              "-p", "test_runlimit_consumer.py", "-v"]
RUNLIMIT_GRAPH = [sys.executable, "scripts/check_runlimit_workspace.py"]
RUNLIMIT_CONTROLS = [sys.executable, "-m", "unittest", "discover", "-s", "scripts",
                     "-p", "test_runlimit_workspace.py", "-v"]
RUNLIMIT_DEFAULT = ["cargo", "test", "-p", "runlimit-core", "-p", "runlimit-memory",
                    "-p", "runlimit-postgres", "-p", "runlimit-http", "-p", "runlimit-axum", "--locked"]
FACADE_FEATURES = [sys.executable, "scripts/check_facade_features.py"]
OUTBOUND_MEASUREMENTS = [sys.executable, "scripts/measure_outbound_http.py", "--check"]
FACADE_CACHE_CONTROLS = [sys.executable, "scripts/test_facade_features.py", "-v"]

# Cargo uplifts one debug executable per binary target, and reference-service
# integration tests spawn it through CARGO_BIN_EXE_*. Cargo releases the build
# directory lock once linking finishes, so a peer command that rebuilds the same
# binary under a different feature selection replaces that file while an earlier
# command is still running the tests that spawn it. Declare the selection each
# labelled command uplifts; a batch may not mix selections for one binary.
REFERENCE_BINARY = "batter-example-reference-service"
# The operator command's live tests spawn it through CARGO_BIN_EXE_batter-flags.
FLAGS_BINARY = "batter-flags-cli"
UPLIFTED_BINARIES = {
    "workspace-tests": ((REFERENCE_BINARY, "all-features"), (FLAGS_BINARY, "all-features")),
    "configuration-hostile-environment": ((REFERENCE_BINARY, "default"),),
    "flags-default": ((FLAGS_BINARY, "default"),),
}


def conflicting_binaries(labels):
    """Return the binaries this batch would uplift under more than one selection."""
    selections = {}
    for label in labels:
        for binary, selection in UPLIFTED_BINARIES.get(label, ()):
            selections.setdefault(binary, set()).add(selection)
    return tuple(sorted(binary for binary, chosen in selections.items() if len(chosen) > 1))


def _scheduled(planned):
    """Return the plan after rejecting schedules that reintroduce a replaced binary.

    A renamed or dropped label would silently disable the declaration above, so
    every declared label must still be scheduled exactly once.
    """
    labels = [label for batches in planned.values() for batch, _ in batches for label in batch]
    if len(set(labels)) != len(labels):
        raise ValueError("matrix labels must be unique")
    missing = sorted(set(UPLIFTED_BINARIES) - set(labels))
    if missing:
        raise ValueError(f"declared uplifted builds are unscheduled: {missing}")
    for part, batches in planned.items():
        for batch, commands in batches:
            if len(batch) != len(commands):
                raise ValueError(f"{part}: every batch command needs exactly one label")
            shared = conflicting_binaries(batch)
            if shared:
                raise ValueError(f"{part}: one batch would rebuild {list(shared)} under "
                                 "conflicting feature selections")
    return planned


def parts():
    """Map each part to ordered batches; a failed batch stops only its own part.

    Focused runs use these batches directly. Each batch uses the bounded process
    runner so sibling outcomes are retained before the part returns. Commands
    that uplift one binary under different feature selections are kept in
    different batches; `_scheduled` refuses a plan that pairs them again.
    """
    return _scheduled({
        # The all-feature workspace run and the default-feature reference tests
        # both uplift the reference executable, so they never share a batch.
        "workspace": [(["workspace-tests", "reference-runner-controls"],
                       [WORKSPACE_TESTS, REFERENCE_RUNNER_TESTS]),
                      (["configuration-hostile-environment", "release-future-sizes"],
                       [HOSTILE_CONFIGURATION, FUTURE_SIZE_RELEASE])],
        # The outbound leaf's tests assert tight timing, so they run alone in
        # their own batch after its library check compiled with the others. The
        # shipped-feature example build excludes the dev-only control client,
        # so it also runs alone rather than beside those timing assertions.
        "no-default-features": [(["core-library", "facade-library", "core-tests", "outbound-library"],
                                 [CORE_CHECK, FACADE_CHECK, CORE_TESTS, OUTBOUND_CHECK]),
                                (["outbound-tests"], [OUTBOUND_TESTS]),
                                (["outbound-shipped-features"], [OUTBOUND_SHIPPED_EXAMPLE]),
                                (["flags-declared"], [FLAGS_DECLARED]),
                                (["at-rest-tests"], [AT_REST_TESTS])],
        "doctests": [(["doctests"], [DOC_TESTS])],
        # Consumer builds use private target directories. The first two batches
        # bound concurrent builds and keep shared facade cache users apart.
        "consumers": [(["facade-feature-controls", "runledger-consumer", "runledger-workspace", "runledger-graph-controls"],
                       [FACADE_FEATURES, RUNLEDGER_CONSUMER, RUNLEDGER_GRAPH, RUNLEDGER_CONTROLS]),
                      (["facade-cache-controls", "runlimit-consumer", "runlimit-isolated-features", "runledger-tool-controls"],
                       [FACADE_CACHE_CONTROLS, RUNLIMIT_CONSUMER, RUNLIMIT_FEATURES, RUNLEDGER_TOOL_CONTROLS]),
                      # The single-facade consumer owns a PostgreSQL container and
                      # a full facade build; keep other consumers out of its batch.
                      (["single-facade-consumer"], [SINGLE_FACADE_CONSUMER])],
        "runlimit": [(["runlimit-default", "runlimit-workspace"],
                      [RUNLIMIT_DEFAULT, RUNLIMIT_GRAPH])],
        "flags": [(["flags-default", "flags-core-bare", "flags-workspace"],
                   [FLAGS_DEFAULT, FLAGS_CORE_BARE, FLAGS_GRAPH])],
        "scripts": [(["runner-controls", "smoke-controls", "sqlx-runner-controls", "runlimit-controls"],
                     [RUNNER_TESTS, SMOKE_TESTS, SQLX_RUNNER_TESTS, RUNLIMIT_CONTROLS]),
                    (["runlimit-consumer-controls", "single-facade-controls", "http-smoke-controls",
                      "flags-controls"],
                     [RUNLIMIT_CONSUMER_CONTROLS, SINGLE_FACADE_CONTROLS, HTTP_SMOKE_CONTROLS,
                      FLAGS_CONTROLS]),
                    (["outbound-measurement-build"], [OUTBOUND_MEASUREMENTS])],
    })


CONSUMER_PARTS = {"consumers", "doctests", "runlimit"}


def selected_batches(planned, selected, jobs):
    if jobs == 1 or set(selected) != CONSUMER_PARTS:
        return [batch for part in selected for batch in planned[part]]

    # These three parts build in independent directories; only the doctests
    # and native default tests use the workspace target. Keep those apart, as
    # well as the two Docker consumers and the two facade-feature cache users.
    # Pair the expensive builds, leaving at most two of them active at a time.
    commands = {label: command for part in selected for labels, batch in planned[part]
                for label, command in zip(labels, batch)}
    groups = [
        ["facade-feature-controls", "runledger-consumer", "runledger-workspace", "runledger-graph-controls"],
        ["runlimit-isolated-features", "runlimit-workspace", "facade-cache-controls", "runledger-tool-controls"],
        ["runlimit-consumer", "runlimit-default"],
        ["single-facade-consumer", "doctests"],
    ]
    batches = [(labels, [commands.pop(label) for label in labels]) for labels in groups]
    if commands:
        raise ValueError(f"combined schedule omitted checks: {sorted(commands)}")
    return batches


# Only these broad test runs are split. Each build and all its shards settle
# before the next batch can replace an executable or start outbound wire tests.
SHARDED = {"workspace-tests", "core-tests"}
BATCH_TIMEOUT = 1500


def run_batch(labels, commands, timeout):
    print(f"Running {', '.join(labels)}", file=sys.stderr, flush=True)
    return run_parallel(commands, timeout=timeout, output_limit=8 * 1024 * 1024,
                        cwd=ROOT, retain_tail=True)


def run_part(batches, jobs):
    for labels, commands in batches:
        timeout = BATCH_TIMEOUT
        split = next((i for i, label in enumerate(labels) if label in SHARDED), None)
        if jobs > 1 and split is not None:
            deadline = monotonic() + timeout
            build_commands = list(commands)
            build_commands[split] = [*commands[split], "--no-run", "--message-format=json-render-diagnostics"]
            build_labels = list(labels)
            build_labels[split] += "-build"
            outcomes = run_batch(build_labels, build_commands, timeout)
            build = outcomes[split]
            render_outcomes(build_labels, outcomes, hide_success_stdout=(build_labels[split],))
            if not all(outcome.ok for outcome in outcomes):
                return 1
            commands = test_shards(commands[split], build.stdout, jobs)
            labels = [f"{labels[split]}-{i + 1}" for i in range(len(commands))]
            timeout = deadline - monotonic()
            if timeout <= 0:
                print("Test budget expired before Cargo shards could start", file=sys.stderr)
                return 1
        outcomes = run_batch(labels, commands, timeout)
        render_outcomes(labels, outcomes)
        if not all(outcome.ok for outcome in outcomes):
            return 1
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    planned = parts()
    parser.add_argument("part", nargs="+", choices=sorted(planned))
    cpus = len(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else os.cpu_count()
    parser.add_argument("--jobs", type=int, choices=range(1, 5),
                        default=min(4, max(1, (cpus or 1) // 2)),
                        help="workspace/core test shards (1 also runs selected parts in their original order)")
    args = parser.parse_args()
    if len(set(args.part)) != len(args.part):
        parser.error("select each matrix part only once")
    return run_part(selected_batches(planned, args.part, args.jobs), args.jobs)


if __name__ == "__main__":
    sys.exit(main())
