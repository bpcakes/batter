"""Partition a Cargo test build into disjoint native Cargo invocations."""

from collections import Counter, defaultdict
import json


# Approximate seconds from the local all-target run. These are scheduling
# hints only. New and renamed targets are always discovered by Cargo.
LONG_TESTS = {
    "container_lifecycle": 21, "online_repair": 13, "scheduling": 12,
    "worker_loop": 11, "non_yielding": 10, "http_lifetime": 8,
    "http_lifetime_observations": 8, "job_enqueue_intents": 8, "startup_signals": 6,
}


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
            weights[("--lib",)] += 1
        elif kind in (["test"], ["bin"], ["example"], ["bench"]):
            selector = ("--" + kind[0], target["name"])
            package_selectors[record["package_id"]].add(selector)
            weights[selector] += LONG_TESTS.get(target["name"], 1) if kind == ["test"] else 1
        else:
            # Let Cargo run the canonical selection for an unfamiliar target.
            return [command]
    if not weights:
        raise ValueError("Cargo produced no test executables for " + " ".join(command))

    # A selector such as --test support can name targets in multiple packages.
    # Assign it once across the entire original package and feature selection.
    base = [arg for arg in command if arg not in ("--all-targets", "--lib", "--tests")]
    groups = [{selector} for selector in weights]
    for package in binaries:
        # Concurrent Cargo invocations can replace the same CARGO_BIN_EXE path
        # while an integration test is spawning it, even with identical features.
        owned = package_selectors[package]
        shared = [group for group in groups if owned & group]
        if len(shared) > 1:
            groups = [group for group in groups if not (owned & group)] + [set.union(*shared)]
    shards = [list(base) for _ in range(min(jobs, len(groups)))]
    loads = [0] * len(shards)
    weighted = [(sum(weights[s] for s in group), sorted(group)) for group in groups]
    for weight, group in sorted(weighted, key=lambda item: (-item[0], item[1])):
        index = min(range(len(shards)), key=loads.__getitem__)
        if len(group) > 1 and "--no-fail-fast" not in shards[index]:
            shards[index].append("--no-fail-fast")
        for selector in group:
            shards[index].extend(selector)
        loads[index] += weight
    return shards
