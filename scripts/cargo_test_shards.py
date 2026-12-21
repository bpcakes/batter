"""Partition a Cargo test build into disjoint native Cargo invocations."""

from collections import Counter, defaultdict
import json


# Approximate wall times. Cargo still discovers new and renamed targets.
LONG_TESTS = {
    "container_lifecycle": 17, "online_migrations": 14, "online_recovery": 12,
    "intents": 11, "scheduling": 9, "queue": 8, "non_yielding": 8, "workflow_runtime": 8,
    "migrations": 8, "supervision": 7, "workflows": 6, "transactions": 6, "workers": 6,
    "scheduling_jobs": 6, "jobs": 5, "phased_worker": 4, "shared_pool": 4, "decision_read": 4,
    "workflow_results": 3, "streaming": 2, "operational": 2, "startup_signals": 1,
    "http_lifetime": 1, "http_lifetime_observations": 1, "periodic": 1,
}
LONG_LIBS = {"runledger_test_support": 16, "runledger_runtime": 14, "runledger_postgres": 3}


def test_shards(command, build_output, jobs):
    # The full --no-run build makes Cargo authoritative about which targets
    # participate (including required-features, bins, examples and benches).
    # Run them through Cargo again so runners, loader paths, package working
    # directories and CARGO_BIN_EXE_* behave exactly as in cargo test.
    weights = Counter()
    binaries = set()
    package_selectors = defaultdict(set)
    for line in build_output.splitlines():
        record = json.loads(line)
        if record.get("reason") != "compiler-artifact" or not record["executable"]:
            continue
        target = record["target"]
        kind = target["kind"]
        if not record["profile"]["test"]:
            if kind == ["bin"]:
                binaries.add(record["package_id"])
            continue
        if kind in (["lib"], ["proc-macro"]):
            weights[("--lib",)] += LONG_LIBS.get(target["name"], 1)
        elif kind in (["test"], ["bin"], ["example"], ["bench"]):
            selector = ("--" + kind[0], target["name"])
            package_selectors[record["package_id"]].add(selector)
            weights[selector] += LONG_TESTS.get(target["name"], 0.2) if kind == ["test"] else 0.2
        else:
            # Let Cargo run the canonical selection for an unfamiliar target.
            return [command]
    if not weights:
        raise ValueError("Cargo produced no test executables for " + " ".join(command))

    # A selector such as --test support can name targets in multiple packages.
    # Assign it once across the entire original package and feature selection.
    selectors = {"--all-targets", "--lib", "--tests", "--test"}
    base = []
    args = iter(command)
    for arg in args:
        if arg == "--test":
            next(args)
        elif arg not in selectors:
            base.append(arg)
    # A plain cargo test includes doctests, which have no --no-run artifacts.
    # Keep Cargo in charge of doctest eligibility, including bin-only packages.
    docs = not selectors.intersection(command)
    if docs and (jobs == 1 or ("--lib",) not in weights):
        return [command]
    groups = [{selector} for selector in weights]
    for package in binaries:
        # Concurrent Cargo invocations can replace the same CARGO_BIN_EXE path
        # while an integration test is spawning it, even with identical features.
        owned = package_selectors[package]
        shared = [group for group in groups if owned & group]
        if len(shared) > 1:
            groups = [group for group in groups if not (owned & group)] + [set.union(*shared)]
    shards = [list(base) for _ in range(min(jobs - int(docs), len(groups)))]
    loads = [0] * len(shards)
    weighted = [(sum(weights[s] for s in group), sorted(group)) for group in groups]
    for weight, group in sorted(weighted, key=lambda item: (-item[0], item[1])):
        index = min(range(len(shards)), key=loads.__getitem__)
        if len(group) > 1 and "--no-fail-fast" not in shards[index]:
            shards[index].append("--no-fail-fast")
        for selector in group:
            shards[index].extend(selector)
        loads[index] += weight
    if docs:
        shards.append([*base, "--doc"])
    return shards
