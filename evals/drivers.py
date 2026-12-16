#!/usr/bin/env python3
"""Normalized headless CLI drivers for claude, codex, and agy."""

from __future__ import annotations

import json
import shutil
import subprocess
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from sandbox import cargo_env


@dataclass
class RunResult:
    provider: str
    model: str
    exit_code: int
    duration_seconds: float
    turns: int
    raw_output: str
    stderr: str


def resolve_binary(name: str) -> str:
    found = shutil.which(name)
    if found:
        return found
    local_bin = Path.home() / ".local" / "bin" / name
    if local_bin.exists():
        return str(local_bin)
    raise FileNotFoundError(f"CLI binary '{name}' not found in PATH or ~/.local/bin")


def parse_model_spec(spec: str) -> tuple[str, str]:
    """Parse '<provider>:<model>' into (provider, model)."""
    if ":" not in spec:
        raise ValueError(
            f"Invalid model spec {spec!r}; expected '<provider>:<model>' "
            "(e.g. 'claude:claude-sonnet-5-5', 'codex:sol', 'agy:gemini-4-carbon-medium')"
        )
    provider, model = spec.split(":", 1)
    if provider not in {"claude", "codex", "agy"}:
        raise ValueError(f"Unsupported provider {provider!r}; use claude, codex, or agy")
    return provider, model


def build_command(provider: str, model: str, prompt: str, work_dir: Path) -> list[str]:
    binary = resolve_binary(provider)
    if provider == "claude":
        return [
            binary,
            "-p",
            prompt,
            "--model",
            model,
            "--output-format",
            "stream-json",
            "--verbose",
            "--dangerously-skip-permissions",
        ]
    if provider == "codex":
        return [
            binary,
            "exec",
            "--model",
            model,
            "--json",
            "--dangerously-bypass-approvals-and-sandbox",
            "--skip-git-repo-check",
            "--ephemeral",
            "-C",
            str(work_dir),
            prompt,
        ]
    if provider == "agy":
        return [
            binary,
            "-p",
            prompt,
            "--model",
            model,
            "--output-format",
            "stream-json",
            "--disable-slash-commands",
            "--dangerously-skip-permissions",
        ]
    raise ValueError(f"Unsupported provider: {provider}")


def count_turns_from_stream(raw_output: str) -> int:
    turns = 0
    for line in raw_output.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            event: dict[str, Any] = json.loads(line)
        except json.JSONDecodeError:
            continue
        ev_type = str(event.get("type", "")).lower()
        if ev_type in {"assistant", "turn.completed", "item.completed", "message"}:
            turns += 1
            continue
        if event.get("event") == "step_update":
            update = event.get("step_update") or {}
            if update.get("step_type") == "agent_response" and update.get("state") == "DONE":
                turns += 1
    return turns


def run_agent(
    provider: str,
    model: str,
    prompt: str,
    work_dir: Path,
    *,
    timeout_seconds: int = 300,
    target_dir: Path | None = None,
) -> RunResult:
    cmd = build_command(provider, model, prompt, work_dir)
    start = time.monotonic()
    try:
        proc = subprocess.run(
            cmd,
            cwd=work_dir,
            env=cargo_env(target_dir),
            capture_output=True,
            text=True,
            timeout=timeout_seconds,
        )
        duration = time.monotonic() - start
        return RunResult(
            provider=provider,
            model=model,
            exit_code=proc.returncode,
            duration_seconds=duration,
            turns=count_turns_from_stream(proc.stdout),
            raw_output=proc.stdout,
            stderr=proc.stderr,
        )
    except subprocess.TimeoutExpired as exc:
        duration = time.monotonic() - start
        stdout = exc.stdout.decode("utf-8", errors="replace") if isinstance(exc.stdout, bytes) else (exc.stdout or "")
        stderr = exc.stderr.decode("utf-8", errors="replace") if isinstance(exc.stderr, bytes) else (exc.stderr or "")
        return RunResult(
            provider=provider,
            model=model,
            exit_code=124,
            duration_seconds=duration,
            turns=count_turns_from_stream(stdout),
            raw_output=stdout,
            stderr=stderr + "\n[eval harness] agent timed out",
        )
