#!/usr/bin/env python3
"""Run the locked Cargo tests in parallel, including the default doctests."""

import argparse
import re
import sys

from parallel_process import render_outcomes
from test_matrix import default_jobs, run_part


def summary(labels, outcomes, *, hide_success_stdout=()):
    counts = []
    for label, outcome in zip(labels, outcomes):
        if not outcome.ok:
            render_outcomes([label], [outcome])
        elif label in hide_success_stdout:
            print(f"Built in {outcome.elapsed_seconds:.2f}s", flush=True)
        else:
            # Fixture subprocesses can print their own filtered libtest results.
            counts.extend(re.findall(rb"^test result: ok\. (\d+) passed; 0 failed; (\d+) ignored; "
                                     rb"\d+ measured; 0 filtered out;",
                                     outcome.stdout, re.MULTILINE))
    if all(outcome.ok for outcome in outcomes) and not hide_success_stdout:
        elapsed = max(outcome.elapsed_seconds for outcome in outcomes)
        totals = (f"{sum(int(p) for p, _ in counts)} passed, {sum(int(i) for _, i in counts)} ignored"
                  if counts else "Tests passed")
        print(f"{totals} in {elapsed:.2f}s")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("-p", "--package", action="append", default=[])
    selection.add_argument("--workspace", action="store_true")
    targets = parser.add_mutually_exclusive_group()
    targets.add_argument("--test", action="append", default=[], metavar="NAME")
    targets.add_argument("--tests", action="store_true")
    targets.add_argument("--all-targets", action="store_true")
    parser.add_argument("--all-features", action="store_true")
    parser.add_argument("--no-default-features", action="store_true")
    parser.add_argument("-F", "--features", action="append", default=[])
    parser.add_argument("-q", "--quiet", action="store_true",
                        help="summarize successful runs, retain full output for failures")
    parser.add_argument("--jobs", type=int, choices=range(1, 5), default=default_jobs(),
                        help="maximum concurrent Cargo test invocations")
    args = parser.parse_args()
    command = ["cargo", "test", "--locked"]
    for name in args.package:
        command.extend(["-p", name])
    for target in args.test:
        command.extend(["--test", target])
    for features in args.features:
        command.extend(["--features", features])
    for flag in ("workspace", "tests", "all_targets", "all_features", "no_default_features"):
        if getattr(args, flag):
            command.append("--" + flag.replace("_", "-"))
    jobs = 1 if len(args.test) == 1 else args.jobs
    return run_part([(["local-tests"], [command])], jobs, report=summary if args.quiet else None)


if __name__ == "__main__":
    sys.exit(main())
