#!/usr/bin/env python3
"""Run the discovered Python script tests in bounded, independent processes."""

import argparse
import os
from pathlib import Path
import sys
import unittest

from scheduling_controls import execute_shards, partition, run_shard


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jobs", type=int, choices=range(1, 5), default=min(4, os.cpu_count() or 1))
    parser.add_argument("--shard", type=int, help=argparse.SUPPRESS)
    args = parser.parse_args()
    script = Path(__file__).resolve()
    suite = unittest.defaultTestLoader.discover(str(script.parent), pattern="test_*.py")
    shards = partition(suite, args.jobs)
    if args.shard is not None:
        if not 0 <= args.shard < args.jobs:
            parser.error("invalid shard index")
        # Run each class's cases consecutively within this worker, as unittest expects.
        tests = sorted(shards[args.shard], key=lambda test: test.id())
        return run_shard(tests, allow_skips=True)
    return execute_shards([sys.executable, str(script)], shards,
                          timeout=900, output_limit=8 * 1024 * 1024)


if __name__ == "__main__":
    sys.exit(main())
