#!/usr/bin/env python3
"""Build isolated, git-free consumer crates for Batter API evals."""

from __future__ import annotations

import json
import os
import shutil
import tempfile
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_TARGET_DIR = Path(tempfile.gettempdir()) / "batter-eval-target"

PACKAGE_LINTS = """
[lints.rust]
warnings = "deny"
unused_must_use = "deny"
"""


def render_cargo_toml(scenario: dict[str, Any], batter_path: Path) -> str:
    name = scenario["package_name"]
    features = scenario.get("batter_features", [])
    dev_features = scenario.get("batter_dev_features", [])
    extra_deps = scenario.get("dependencies", [])
    extra_dev_deps = scenario.get("dev_dependencies", [])

    batter_dep = (
        f'batter = {{ path = {json.dumps(str(batter_path))}, '
        f'default-features = false, features = {json.dumps(features)} }}'
    )
    deps_lines = [batter_dep, *extra_deps]

    dev_lines = []
    if dev_features:
        dev_lines.append(
            f'batter = {{ path = {json.dumps(str(batter_path))}, '
            f'default-features = false, features = {json.dumps(dev_features)} }}'
        )
    dev_lines.extend(extra_dev_deps)

    sections = [
        "[package]",
        f'name = {json.dumps(name)}',
        'version = "0.0.0"',
        'edition = "2024"',
        'publish = false',
        "",
        "[workspace]",
        'resolver = "3"',
        "",
        "[dependencies]",
        *deps_lines,
    ]
    if dev_lines:
        sections.extend(["", "[dev-dependencies]", *dev_lines])
    sections.append(PACKAGE_LINTS.strip())
    return "\n".join(sections) + "\n"


def export_public_docs(batter_path: Path, docs_out: Path) -> None:
    """Copy only Batter's public facade and crate lib.rs doc headers for offline reference."""
    docs_out.mkdir(parents=True, exist_ok=True)
    readme = REPO_ROOT / "README.md"
    if readme.exists():
        shutil.copy2(readme, docs_out / "README.md")
    arch = REPO_ROOT / "docs" / "architecture.md"
    if arch.exists():
        shutil.copy2(arch, docs_out / "architecture.md")
    facade = batter_path / "src" / "lib.rs"
    if facade.exists():
        shutil.copy2(facade, docs_out / "batter_facade_lib.rs")


def create_sandbox(
    scenario_dir: Path,
    scenario: dict[str, Any],
    work_dir: Path,
    *,
    solution_override: Path | None = None,
) -> Path:
    """Materialize a clean standalone Cargo crate for a single eval trial."""
    if work_dir.exists():
        shutil.rmtree(work_dir)
    work_dir.mkdir(parents=True, exist_ok=True)

    batter_path = REPO_ROOT / "crates" / "batter"
    (work_dir / "Cargo.toml").write_text(
        render_cargo_toml(scenario, batter_path),
        encoding="utf-8",
    )

    starter_dir = scenario_dir / "starter"
    shutil.copytree(starter_dir, work_dir, dirs_exist_ok=True)

    lockfile = REPO_ROOT / "Cargo.lock"
    if lockfile.exists():
        shutil.copy2(lockfile, work_dir / "Cargo.lock")

    cargo_dir = work_dir / ".cargo"
    cargo_dir.mkdir(exist_ok=True)
    (cargo_dir / "config.toml").write_text("[net]\noffline = true\n", encoding="utf-8")

    if solution_override is not None:
        shutil.copy2(solution_override, work_dir / "src" / "lib.rs")

    export_public_docs(batter_path, work_dir / "docs")
    return work_dir


def inject_oracle(scenario_dir: Path, work_dir: Path) -> None:
    """Copy hidden fault-injection tests into the trial crate after the agent exits."""
    oracle_dir = scenario_dir / "oracle"
    if oracle_dir.exists():
        shutil.copytree(oracle_dir, work_dir, dirs_exist_ok=True)


def cargo_env(target_dir: Path | None = None) -> dict[str, str]:
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(target_dir or DEFAULT_TARGET_DIR)
    env.setdefault("CARGO_TERM_COLOR", "never")
    return env
