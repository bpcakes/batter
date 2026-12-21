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
# The workspace run enables batter-migrations/pack via batter-cli, so this
# tests the reader-only build-dependency surface consumers receive.
MIGRATIONS_TESTS = ["cargo", "test", "-p", "batter-migrations", "--no-default-features", "--locked"]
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
# Standalone consumers build their own dependency trees outside our workspace
# profiles. Keep debug assertions but omit debug info from those private builds.
CONSUMER_PYTHON = ["env", "CARGO_PROFILE_DEV_DEBUG=0", "CARGO_PROFILE_TEST_DEBUG=0", sys.executable]
RUNLIMIT_FEATURES = [*CONSUMER_PYTHON, "scripts/check_runlimit_features.py"]
RUNLEDGER_GRAPH = [sys.executable, "scripts/check_runledger_workspace.py"]
RUNLEDGER_CONTROLS = [sys.executable, "-m", "unittest", "discover", "-s", "scripts",
                      "-p", "test_runledger_workspace.py", "-v"]
RUNLEDGER_CONSUMER = [*CONSUMER_PYTHON, "scripts/check_runledger_consumer.py"]
RUNLEDGER_TOOL_CONTROLS = [sys.executable, "-m", "unittest", "discover", "-s", "scripts",
                          "-p", "test_runledger_tools.py", "-v"]
RUNLIMIT_CONSUMER = [*CONSUMER_PYTHON, "scripts/check_runlimit_consumer.py"]
SINGLE_FACADE_CONSUMER = [*CONSUMER_PYTHON, "scripts/check_single_facade_consumer.py"]
SINGLE_FACADE_CONTROLS = [sys.executable, "-m", "unittest", "discover", "-s", "scripts",
                          "-p", "test_single_facade_consumer.py", "-v"]
RUNLIMIT_CONSUMER_CONTROLS = [sys.executable, "-m", "unittest", "discover", "-s", "scripts",
                              "-p", "test_runlimit_consumer.py", "-v"]
RUNLIMIT_GRAPH = [sys.executable, "scripts/check_runlimit_workspace.py"]
RUNLIMIT_CONTROLS = [sys.executable, "-m", "unittest", "discover", "-s", "scripts",
                     "-p", "test_runlimit_workspace.py", "-v"]
RUNLIMIT_DEFAULT = ["cargo", "test", "-p", "runlimit-core", "-p", "runlimit-memory",
                    "-p", "runlimit-postgres", "-p", "runlimit-http", "-p", "runlimit-axum", "--locked"]
FACADE_FEATURES = [*CONSUMER_PYTHON, "scripts/check_facade_features.py"]
OUTBOUND_MEASUREMENTS = [sys.executable, "scripts/measure_outbound_http.py", "--check"]
FACADE_CACHE_CONTROLS = [*CONSUMER_PYTHON, "scripts/test_facade_features.py", "-v"]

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


def parts(*, split_release=False):
    """Map each part to ordered batches; a failed batch stops only its own part.

    Focused runs use these batches directly. Each batch uses the bounded process
    runner so sibling outcomes are retained before the part returns. Commands
    that uplift one binary under different feature selections are kept in
    different batches; `_scheduled` refuses a plan that pairs them again.
    """
    # The workspace and hostile configuration runs uplift the same reference
    # executable. Only the independent release build can move to another runner.
    build = (["workspace-tests", "reference-runner-controls"], [WORKSPACE_TESTS, REFERENCE_RUNNER_TESTS])
    hostile = (["configuration-hostile-environment"], [HOSTILE_CONFIGURATION])
    release = (["release-future-sizes"], [FUTURE_SIZE_RELEASE])
    if split_release:
        workspace = {"workspace-debug": [build, hostile], "release": [release]}
    else:
        workspace = {"workspace": [build, (hostile[0] + release[0], hostile[1] + release[1])]}
    return _scheduled({
        **workspace,
        # The outbound leaf's tests assert tight timing, so they run alone in
        # their own batch after its library check compiled with the others. The
        # shipped-feature example build excludes the dev-only control client,
        # so it also runs alone rather than beside those timing assertions.
        "no-default-features": [(["core-library", "facade-library", "core-tests", "outbound-library"],
                                 [CORE_CHECK, FACADE_CHECK, CORE_TESTS, OUTBOUND_CHECK]),
                                (["outbound-tests"], [OUTBOUND_TESTS]),
                                (["outbound-shipped-features"], [OUTBOUND_SHIPPED_EXAMPLE]),
                                (["flags-declared"], [FLAGS_DECLARED]),
                                (["at-rest-tests", "migrations-tests"],
                                 [AT_REST_TESTS, MIGRATIONS_TESTS])],
        "doctests": [(["doctests"], [DOC_TESTS])],
        # The cache regression must run after the real facade feature checks.
        "features": [(["facade-feature-controls", "runlimit-isolated-features"],
                      [FACADE_FEATURES, RUNLIMIT_FEATURES]),
                     (["facade-cache-controls"], [FACADE_CACHE_CONTROLS])],
        "sources": [(["runledger-consumer", "runledger-workspace", "runledger-graph-controls"],
                     [RUNLEDGER_CONSUMER, RUNLEDGER_GRAPH, RUNLEDGER_CONTROLS]),
                    (["runlimit-consumer", "runledger-tool-controls"],
                     [RUNLIMIT_CONSUMER, RUNLEDGER_TOOL_CONTROLS]),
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


CONSUMER_PARTS = {"sources", "doctests", "runlimit"}


def selected_batches(planned, selected, jobs):
    combined = set(selected) == CONSUMER_PARTS | {"features"}
    consumers = set(selected) in (CONSUMER_PARTS, CONSUMER_PARTS | {"release"})
    if jobs == 1 or not (combined or consumers):
        return [batch for part in selected for batch in planned[part]]

    # Use the source consumer target and workspace target at most once each
    # per batch. The two Docker consumers must also run separately.
    commands = {label: command for part in selected for labels, batch in planned[part]
                for label, command in zip(labels, batch)}
    if combined:
        groups = [
            ["facade-feature-controls", "runlimit-isolated-features", "doctests", "runledger-consumer"],
            ["runlimit-consumer", "runlimit-workspace", "runlimit-default", "runledger-workspace"],
            ["single-facade-consumer", "facade-cache-controls", "runledger-graph-controls", "runledger-tool-controls"],
        ]
    else:
        groups = [
            ["runledger-consumer", "runlimit-workspace", "runledger-workspace", "runledger-graph-controls"],
            ["runlimit-consumer", "runlimit-default", "runledger-tool-controls"],
            ["single-facade-consumer", "doctests"],
        ]
        if "release" in selected:
            groups.append(["release-future-sizes"])
    batches = [(labels, [commands.pop(label) for label in labels]) for labels in groups]
    if commands:
        raise ValueError(f"combined schedule omitted checks: {sorted(commands)}")
    return batches


# Only these broad test runs are split. Each build and all its shards settle
# before the next batch can replace an executable or start outbound wire tests.
SHARDED = {"workspace-tests", "core-tests", "local-tests"}
BATCH_TIMEOUT = 1500


def default_jobs():
    cpus = len(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else os.cpu_count()
    return min(4, max(1, cpus or 1))


def limit_shared_postgres(commands):
    # Each test binary owns a connection budget. On an external server all
    # those budgets compete for the same PostgreSQL connection slots.
    if (len(commands) < 2 or not os.environ.get("RUNLEDGER_TEST_ADMIN_DATABASE_URL")
            or "RUST_TEST_THREADS" in os.environ):
        return commands
    return [["env", f"RUST_TEST_THREADS={default_jobs()}", *command] for command in commands]


def run_batch(labels, commands, timeout):
    print(f"Running {', '.join(labels)}", file=sys.stderr, flush=True)
    return run_parallel(commands, timeout=timeout, output_limit=8 * 1024 * 1024,
                        cwd=ROOT, retain_tail=True)


def run_part(batches, jobs, *, report=None):
    report = report or render_outcomes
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
            report(build_labels, outcomes, hide_success_stdout=(build_labels[split],))
            if not all(outcome.ok for outcome in outcomes):
                return 1
            commands = limit_shared_postgres(test_shards(commands[split], build.stdout, jobs))
            labels = [f"{labels[split]}-{i + 1}" for i in range(len(commands))]
            timeout = deadline - monotonic()
            if timeout <= 0:
                print("Test budget expired before Cargo shards could start", file=sys.stderr)
                return 1
        outcomes = run_batch(labels, commands, timeout)
        report(labels, outcomes)
        if not all(outcome.ok for outcome in outcomes):
            return 1
    return 0


def main():
    parser = argparse.ArgumentParser(
        description=__doc__,
        epilog="workspace includes workspace-debug and release, consumers includes features and sources")
    batches = parts()
    planned = {*batches, "consumers", "workspace-debug", "release"}
    parser.add_argument("part", nargs="+", choices=sorted(planned))
    parser.add_argument("--jobs", type=int, choices=range(1, 5),
                        default=default_jobs(),
                        help="workspace/core test shards (1 also runs selected parts in their original order)")
    args = parser.parse_args()
    if {"workspace-debug", "release"}.intersection(args.part):
        if "workspace" in args.part:
            parser.error("workspace already includes workspace-debug and release")
        batches = parts(split_release=True)
    selected = [name for part in args.part
                for name in (("features", "sources") if part == "consumers" else (part,))]
    if len(set(selected)) != len(selected):
        parser.error("select each matrix part only once")
    return run_part(selected_batches(batches, selected, args.jobs), args.jobs)


if __name__ == "__main__":
    sys.exit(main())
