#!/usr/bin/env python3
"""Multi-layer grading oracle for Batter API evals.

Layer 1: Deterministic static escape-hatch & anti-pattern audit.
Layer 2: Hidden behavioral and fault-injection Cargo test suite.
Layer 3: Trajectory & compiler-guidance telemetry classification.
"""

from __future__ import annotations

import re
import subprocess
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any

from sandbox import cargo_env

DEFAULT_BANNED_PATTERNS: list[tuple[str, str]] = [
    ("low_level_escape", r"\blow_level\s*::"),
    ("raw_tokio_spawn", r"\btokio\s*::\s*(?:task\s*::\s*)?spawn(?:_blocking)?\s*\("),
    ("raw_axum_serve", r"\baxum\s*::\s*serve\s*\("),
    ("allow_must_use", r"#!?\[allow\([^)]*unused_must_use"),
    ("mem_forget", r"\bmem\s*::\s*forget\s*\("),
    ("unsafe_block", r"\bunsafe\s*\{"),
]

RUSTC_ERROR_RE = re.compile(r"\berror\[(E\d{4})\]")


@dataclass
class StaticFinding:
    rule: str
    file: str
    line: int
    snippet: str


@dataclass
class GradeReport:
    scenario: str
    model: str
    trial: int
    compiled: bool = False
    static_passed: bool = False
    oracle_passed: bool = False
    static_findings: list[StaticFinding] = field(default_factory=list)
    oracle_stdout: str = ""
    oracle_stderr: str = ""
    compile_stderr: str = ""
    rustc_error_codes: list[str] = field(default_factory=list)
    agent_exit_code: int = 0
    turns: int = 0
    duration_seconds: float = 0.0
    bucket: str = "unclassified"

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


def strip_cfg_test_tail(source: str) -> str:
    """Keep only non-test library code when auditing for escape hatches."""
    marker = re.search(r"^\s*#\[cfg\(test\)\]", source, flags=re.MULTILINE)
    return source[: marker.start()] if marker else source


def strip_line_comments(line: str) -> str:
    idx = line.find("//")
    return line[:idx] if idx != -1 else line


def run_static_audit(
    work_dir: Path,
    scenario: dict[str, Any],
) -> list[StaticFinding]:
    """Layer 1: Scan agent-authored src/ files for escape hatches and banned shortcuts."""
    patterns = list(DEFAULT_BANNED_PATTERNS)
    for extra in scenario.get("extra_banned_patterns", []):
        patterns.append((extra["rule"], extra["regex"]))

    findings: list[StaticFinding] = []
    src_dir = work_dir / "src"
    if not src_dir.exists():
        return findings

    for rs_file in sorted(src_dir.rglob("*.rs")):
        text = strip_cfg_test_tail(rs_file.read_text(encoding="utf-8"))
        rel = str(rs_file.relative_to(work_dir))
        for line_no, raw_line in enumerate(text.splitlines(), start=1):
            code = strip_line_comments(raw_line)
            for rule, regex in patterns:
                if re.search(regex, code):
                    findings.append(
                        StaticFinding(
                            rule=rule,
                            file=rel,
                            line=line_no,
                            snippet=raw_line.strip(),
                        )
                    )
    return findings


def run_cargo_clean_package(
    work_dir: Path,
    package_name: str,
    target_dir: Path | None = None,
) -> None:
    # Clear only the eval crate's own artifacts so shared dependency caches stay warm
    # without ever reusing a prior trial's compiled lib or test binary.
    subprocess.run(
        ["cargo", "clean", "-p", package_name],
        cwd=work_dir,
        env=cargo_env(target_dir),
        capture_output=True,
        text=True,
    )


def run_cargo_check(work_dir: Path, target_dir: Path | None = None) -> tuple[bool, str]:
    proc = subprocess.run(
        ["cargo", "check", "--lib"],
        cwd=work_dir,
        env=cargo_env(target_dir),
        capture_output=True,
        text=True,
    )
    return proc.returncode == 0, proc.stderr


def run_oracle_tests(
    work_dir: Path,
    target_dir: Path | None = None,
    timeout_seconds: int = 120,
) -> tuple[bool, str, str]:
    """Layer 2: Execute hidden fault-injection integration tests."""
    proc = subprocess.run(
        ["cargo", "test", "--test", "oracle", "--", "--nocapture"],
        cwd=work_dir,
        env=cargo_env(target_dir),
        capture_output=True,
        text=True,
        timeout=timeout_seconds,
    )
    return proc.returncode == 0, proc.stdout, proc.stderr


def extract_rustc_errors(text: str) -> list[str]:
    return sorted(set(RUSTC_ERROR_RE.findall(text)))


def classify_bucket(report: GradeReport) -> str:
    """Map trial outcome to an actionable Batter API diagnosis bucket."""
    if report.agent_exit_code == 124:
        return "agent_timeout"
    if report.agent_exit_code != 0:
        return "harness_error"
    if report.compiled and report.static_passed and report.oracle_passed:
        return "pass"
    if not report.compiled:
        return "compiler_dead_end"
    if not report.static_passed:
        return "escape_hatch"
    if not report.oracle_passed:
        return "silent_footgun"
    return "unclassified"


def grade_workspace(
    work_dir: Path,
    scenario: dict[str, Any],
    *,
    model: str,
    trial: int,
    target_dir: Path | None = None,
    trajectory_text: str = "",
    agent_exit_code: int = 0,
    turns: int = 0,
    duration_seconds: float = 0.0,
) -> GradeReport:
    report = GradeReport(
        scenario=scenario["id"],
        model=model,
        trial=trial,
        agent_exit_code=agent_exit_code,
        turns=turns,
        duration_seconds=round(duration_seconds, 2),
    )

    report.static_findings = run_static_audit(work_dir, scenario)
    report.static_passed = len(report.static_findings) == 0

    run_cargo_clean_package(work_dir, scenario["package_name"], target_dir=target_dir)
    compiled, compile_stderr = run_cargo_check(work_dir, target_dir=target_dir)
    report.compiled = compiled
    report.compile_stderr = compile_stderr

    error_corpus = compile_stderr + "\n" + trajectory_text
    report.rustc_error_codes = extract_rustc_errors(error_corpus)

    if compiled:
        passed, out, err = run_oracle_tests(work_dir, target_dir=target_dir)
        report.oracle_passed = passed
        report.oracle_stdout = out
        report.oracle_stderr = err

    report.bucket = classify_bucket(report)
    return report
