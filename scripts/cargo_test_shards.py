"""Partition a Cargo test build into disjoint native Cargo invocations."""

from collections import Counter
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
    for line in build_output.splitlines():
        record = json.loads(line)
        if (record.get("reason") != "compiler-artifact" or not record["executable"]
                or not record["profile"]["test"]):
            continue
        target = record["target"]
        kind = target["kind"]
        if kind in (["lib"], ["proc-macro"]):
            weights[("--lib",)] += 1
        elif kind in (["test"], ["bin"], ["example"], ["bench"]):
            selector = ("--" + kind[0], target["name"])
            weights[selector] += LONG_TESTS.get(target["name"], 1) if kind == ["test"] else 1
        else:
            # Let Cargo run the canonical selection for an unfamiliar target.
            return [command]
    if not weights:
        raise ValueError("Cargo produced no test executables for " + " ".join(command))

    # A selector such as --test support can name targets in multiple packages.
    # Assign it once across the entire original package and feature selection.
    base = [arg for arg in command if arg not in ("--all-targets", "--lib", "--tests")]
    shards = [list(base) for _ in range(min(jobs, len(weights)))]
    loads = [0] * len(shards)
    for selector in sorted(weights, key=lambda item: (-weights[item], item)):
        index = min(range(len(shards)), key=loads.__getitem__)
        shards[index].extend(selector)
        loads[index] += weights[selector]
    return shards
