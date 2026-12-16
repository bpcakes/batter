#!/usr/bin/env python3
"""Run Batter Rust API safety evals against cheap/mid-tier coding models."""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import sys
import tempfile
import threading
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from drivers import parse_model_spec, run_agent
from grading import GradeReport, grade_workspace
from sandbox import DEFAULT_TARGET_DIR, create_sandbox, inject_oracle

EVALS_ROOT = Path(__file__).resolve().parent
SCENARIOS_ROOT = EVALS_ROOT / "scenarios"
RESULTS_ROOT = EVALS_ROOT / "results"

MODEL_TIERS: dict[str, list[str]] = {
    "standard": [
        "claude:sonnet",
        "codex:gpt-6.1-sol",
        "agy:gemini-4-hydrogen-medium",
    ],
    "cheap": [
        "claude:haiku",
        "codex:gpt-6.1-terra",
        "agy:gemini-4-hydrogen-low",
    ],
}
DEFAULT_MODELS = MODEL_TIERS["standard"]


def load_scenarios(selected: list[str] | None = None) -> list[tuple[Path, dict[str, Any]]]:
    scenarios: list[tuple[Path, dict[str, Any]]] = []
    for scenario_json in sorted(SCENARIOS_ROOT.glob("*/scenario.json")):
        data = json.loads(scenario_json.read_text(encoding="utf-8"))
        if selected and data["id"] not in selected:
            continue
        scenarios.append((scenario_json.parent, data))
    if not scenarios:
        raise SystemExit("No matching scenarios found.")
    return scenarios


def verify_oracles(
    scenarios: list[tuple[Path, dict[str, Any]]],
    target_dir: Path,
) -> int:
    """Verify every scenario's oracle passes reference/good.rs and catches reference/footgun.rs."""
    failures = 0
    with tempfile.TemporaryDirectory(prefix="batter-eval-oracle-check-") as tmp:
        tmp_root = Path(tmp)
        for scenario_dir, scenario in scenarios:
            sid = scenario["id"]
            good_src = scenario_dir / "reference" / "good.rs"
            footgun_src = scenario_dir / "reference" / "footgun.rs"

            good_dir = create_sandbox(
                scenario_dir, scenario, tmp_root / f"{sid}_good", solution_override=good_src
            )
            inject_oracle(scenario_dir, good_dir)
            good_report = grade_workspace(
                good_dir, scenario, model="reference:good", trial=1, target_dir=target_dir
            )

            footgun_dir = create_sandbox(
                scenario_dir, scenario, tmp_root / f"{sid}_footgun", solution_override=footgun_src
            )
            inject_oracle(scenario_dir, footgun_dir)
            footgun_report = grade_workspace(
                footgun_dir, scenario, model="reference:footgun", trial=1, target_dir=target_dir
            )

            expected_bad = set(scenario.get("expected_footgun_buckets", ["silent_footgun", "escape_hatch"]))
            good_ok = good_report.bucket == "pass"
            bad_ok = footgun_report.bucket in expected_bad

            status = "OK" if (good_ok and bad_ok) else "FAIL"
            print(
                f"[{status}] {sid}: good={good_report.bucket} | "
                f"footgun={footgun_report.bucket} (expected {sorted(expected_bad)})"
            )
            if not good_ok:
                failures += 1
                print(f"  good static findings: {good_report.static_findings}")
                print(f"  good compile stderr:\n{good_report.compile_stderr}")
                print(f"  good oracle stdout:\n{good_report.oracle_stdout}")
                print(f"  good oracle stderr:\n{good_report.oracle_stderr}")
            if not bad_ok:
                failures += 1
                print(f"  footgun unexpectedly got bucket={footgun_report.bucket}")
                print(f"  footgun compile stderr:\n{footgun_report.compile_stderr}")
    return 1 if failures else 0


def run_single_trial(
    scenario_dir: Path,
    scenario: dict[str, Any],
    model_spec: str,
    trial: int,
    run_dir: Path,
    target_dir: Path,
    timeout_seconds: int,
) -> GradeReport:
    provider, model = parse_model_spec(model_spec)
    safe_model = model_spec.replace(":", "__").replace("/", "_")
    trial_dir = run_dir / f"{scenario['id']}__{safe_model}__t{trial}"
    trial_dir.mkdir(parents=True, exist_ok=True)
    # Place the agent workspace in /tmp outside the Batter repo so parent AGENTS.md
    # or repo-level instructions are never auto-loaded into the trial.
    tmp_work = Path(tempfile.mkdtemp(prefix=f"batter-eval-{scenario['id']}-"))
    work_dir = create_sandbox(scenario_dir, scenario, tmp_work)

    base_prompt = (scenario_dir / "prompt.md").read_text(encoding="utf-8")
    prompt = (
        base_prompt.strip()
        + "\n\nConstraints: Work strictly inside this workspace directory. "
        "Edit `src/lib.rs`, run `cargo check --lib` to verify it compiles cleanly, "
        "and finish once your implementation is complete.\n"
    )
    agent_res = run_agent(
        provider,
        model,
        prompt,
        work_dir,
        timeout_seconds=timeout_seconds,
        target_dir=target_dir,
    )

    (trial_dir / "trajectory.jsonl").write_text(agent_res.raw_output, encoding="utf-8")
    (trial_dir / "agent.stderr").write_text(agent_res.stderr, encoding="utf-8")
    submitted_lib = work_dir / "src" / "lib.rs"
    if submitted_lib.exists():
        (trial_dir / "submitted_lib.rs").write_text(
            submitted_lib.read_text(encoding="utf-8"),
            encoding="utf-8",
        )

    inject_oracle(scenario_dir, work_dir)
    report = grade_workspace(
        work_dir,
        scenario,
        model=model_spec,
        trial=trial,
        target_dir=target_dir,
        trajectory_text=agent_res.raw_output + "\n" + agent_res.stderr,
        agent_exit_code=agent_res.exit_code,
        turns=agent_res.turns,
        duration_seconds=agent_res.duration_seconds,
    )
    (trial_dir / "grade.json").write_text(
        json.dumps(report.to_dict(), indent=2),
        encoding="utf-8",
    )
    return report


def render_markdown_summary(reports: list[GradeReport]) -> str:
    lines = [
        "# Batter API Eval Scorecard",
        "",
        "| Scenario | Model | Trial | Bucket | Compiled | Static | Oracle | Turns | Time (s) | Rustc Codes |",
        "| :--- | :--- | :---: | :--- | :---: | :---: | :---: | :---: | :---: | :--- |",
    ]
    for r in sorted(reports, key=lambda x: (x.scenario, x.model, x.trial)):
        codes = ", ".join(r.rustc_error_codes) or "-"
        lines.append(
            f"| {r.scenario} | {r.model} | {r.trial} | **{r.bucket}** | "
            f"{'yes' if r.compiled else 'no'} | {'yes' if r.static_passed else 'no'} | "
            f"{'yes' if r.oracle_passed else 'no'} | {r.turns} | {r.duration_seconds:.1f} | {codes} |"
        )

    counts: dict[str, int] = {}
    for r in reports:
        counts[r.bucket] = counts.get(r.bucket, 0) + 1
    lines.extend(["", "## Failure Bucket Totals", ""])
    for bucket, count in sorted(counts.items()):
        lines.append(f"- **{bucket}**: {count}/{len(reports)}")
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Batter Rust API safety eval harness")
    parser.add_argument(
        "--oracle-check",
        action="store_true",
        help="Verify all scenario oracles against reference/good.rs and reference/footgun.rs (no LLM calls).",
    )
    parser.add_argument(
        "--scenarios",
        help="Comma-separated scenario IDs to run (default: all).",
    )
    parser.add_argument(
        "--tier",
        choices=["standard", "cheap", "all"],
        default="standard",
        help="Preset model tier when --models is omitted (default: standard).",
    )
    parser.add_argument(
        "--models",
        help="Comma-separated '<provider>:<model>' specs (overrides --tier).",
    )
    parser.add_argument(
        "--trials",
        type=int,
        default=1,
        help="Number of trials per (scenario, model) pair (default: 1; use 3 for pass^3).",
    )
    parser.add_argument(
        "--jobs",
        type=int,
        default=3,
        help="Max concurrent eval trials (default: 3).",
    )
    parser.add_argument(
        "--timeout",
        type=int,
        default=300,
        help="Per-trial agent timeout in seconds (default: 300).",
    )
    parser.add_argument(
        "--target-dir",
        type=Path,
        default=DEFAULT_TARGET_DIR,
        help="Shared CARGO_TARGET_DIR for fast incremental builds.",
    )
    args = parser.parse_args(argv)

    selected = [s.strip() for s in args.scenarios.split(",") if s.strip()] if args.scenarios else None
    scenarios = load_scenarios(selected)

    if args.oracle_check:
        return verify_oracles(scenarios, args.target_dir)

    if args.models:
        models = [m.strip() for m in args.models.split(",") if m.strip()]
    elif args.tier == "all":
        models = [*MODEL_TIERS["standard"], *MODEL_TIERS["cheap"]]
    else:
        models = list(MODEL_TIERS[args.tier])
    for spec in models:
        parse_model_spec(spec)

    timestamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    run_dir = RESULTS_ROOT / timestamp
    run_dir.mkdir(parents=True, exist_ok=True)

    work_items = [
        (scenario_dir, scenario, model_spec, trial)
        for scenario_dir, scenario in scenarios
        for model_spec in models
        for trial in range(1, args.trials + 1)
    ]

    scenario_locks = {scen["id"]: threading.Lock() for _, scen in scenarios}

    def run_locked(
        s_dir: Path,
        scen: dict[str, Any],
        m_spec: str,
        trial: int,
    ) -> GradeReport:
        with scenario_locks[scen["id"]]:
            return run_single_trial(
                s_dir,
                scen,
                m_spec,
                trial,
                run_dir,
                args.target_dir,
                args.timeout,
            )

    reports: list[GradeReport] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, args.jobs)) as pool:
        futures = {
            pool.submit(run_locked, s_dir, scen, m_spec, trial): (scen["id"], m_spec, trial)
            for s_dir, scen, m_spec, trial in work_items
        }
        for fut in concurrent.futures.as_completed(futures):
            sid, m_spec, trial = futures[fut]
            report = fut.result()
            reports.append(report)
            print(f"[{report.bucket}] {sid} | {m_spec} | trial {trial} ({report.duration_seconds:.1f}s)")

    summary_md = render_markdown_summary(reports)
    (run_dir / "summary.md").write_text(summary_md, encoding="utf-8")
    (run_dir / "results.json").write_text(
        json.dumps([r.to_dict() for r in reports], indent=2),
        encoding="utf-8",
    )
    print(f"\nScorecard written to {run_dir / 'summary.md'}")
    print(summary_md)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
