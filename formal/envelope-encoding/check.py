"""Check the Lean envelope-encoding proof, its axiom set, and mutation controls."""
from __future__ import annotations

import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
PROOF = HERE / "EnvelopeEncoding.lean"
TOOLCHAIN = HERE / "lean-toolchain"
ALLOWED_AXIOMS = {"propext", "Classical.choice", "Quot.sound"}
REQUIRED_THEOREMS = {
    "EnvelopeEncoding.equivalent",
    "EnvelopeEncoding.bounded",
    "EnvelopeEncoding.encoded_size",
    "EnvelopeEncoding.be16_roundtrip",
    "EnvelopeEncoding.be32_roundtrip",
    "EnvelopeEncoding.max_body_fits_u32",
}
AXIOM_LINE = re.compile(r"^'([^']+)' depends on axioms: \[([^\]]*)\]\s*$")
NO_AXIOM_LINE = re.compile(r"^'([^']+)' does not depend on any axioms\s*$")


def run_lean(lean: Path, source: str) -> subprocess.CompletedProcess[str]:
    with tempfile.TemporaryDirectory(prefix="batter-lean-check-") as work:
        path = Path(work) / PROOF.name
        path.write_text(source, encoding="utf-8")
        return subprocess.run(
            [str(lean), "-DwarningAsError=true", str(path)],
            cwd=HERE,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=120,
        )


def verify_version(lean: Path) -> None:
    expected_tag = TOOLCHAIN.read_text(encoding="utf-8").strip()
    match = re.fullmatch(r"leanprover/lean4:v([0-9]+\.[0-9]+\.[0-9]+)", expected_tag)
    if not match:
        raise SystemExit(f"Unexpected lean-toolchain format: {expected_tag!r}")
    expected_version = match.group(1)
    result = subprocess.run(
        [str(lean), "--short-version"],
        cwd=HERE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=30,
    )
    actual_version = result.stdout.strip()
    if result.returncode != 0 or actual_version != expected_version:
        details = "\n".join(
            part for part in (result.stdout.strip(), result.stderr.strip()) if part
        )
        raise SystemExit(
            f"Expected Lean version {expected_version} (from lean-toolchain), got:\n{details}"
        )
    print(f"Lean {actual_version}")


def parse_axioms(output: str) -> dict[str, set[str]]:
    seen: dict[str, set[str]] = {}
    for line in output.splitlines():
        if match := AXIOM_LINE.match(line):
            theorem, raw = match.group(1), match.group(2).strip()
            axioms = {item.strip() for item in raw.split(",") if item.strip()}
        elif match := NO_AXIOM_LINE.match(line):
            theorem, axioms = match.group(1), set()
        else:
            continue
        if theorem in seen:
            raise SystemExit(f"Duplicate #print axioms output for: {theorem}\n{output}")
        seen[theorem] = axioms
    return seen


def verify_axioms(output: str) -> None:
    seen = parse_axioms(output)
    missing = REQUIRED_THEOREMS - set(seen)
    if missing:
        raise SystemExit(f"Missing #print axioms output for: {sorted(missing)}\n{output}")
    for theorem, axioms in sorted(seen.items()):
        unexpected = axioms - ALLOWED_AXIOMS
        if unexpected:
            raise SystemExit(f"Theorem {theorem} uses disallowed axioms: {sorted(unexpected)}")
    print(f"Verified {len(seen)} theorems against standard axiom allowlist {sorted(ALLOWED_AXIOMS)}")


def verify_mutation_control(
    lean: Path,
    source: str,
    *,
    label: str,
    expected_diagnostics: tuple[str, ...],
    broken_theorem: str,
) -> None:
    result = run_lean(lean, source)
    if result.returncode != 1:
        raise SystemExit(
            f"Mutation control '{label}' exited with code {result.returncode} (expected 1):\n{result.stdout}"
        )
    missing_diagnostics = [text for text in expected_diagnostics if text not in result.stdout]
    if missing_diagnostics:
        raise SystemExit(
            f"Mutation control '{label}' failed without expected diagnostics {missing_diagnostics}:\n{result.stdout}"
        )
    axioms = parse_axioms(result.stdout)
    if "sorryAx" not in axioms.get(broken_theorem, set()):
        raise SystemExit(
            f"Mutation control '{label}' did not break {broken_theorem} as expected:\n{result.stdout}"
        )
    print(f"Mutation control '{label}' rejected ({broken_theorem}) as expected")


def mutate_once(source: str, old: str, new: str, label: str) -> str:
    if source.count(old) != 1:
        raise SystemExit(f"Expected exactly one occurrence of {old!r} for mutation '{label}'")
    return source.replace(old, new, 1)


def resolve_lean(raw: str) -> Path:
    has_separator = os.sep in raw or (os.altsep is not None and os.altsep in raw)
    if not has_separator:
        found = shutil.which(raw)
        if not found:
            raise SystemExit(f"Lean executable not found on PATH: {raw}")
        path = Path(os.path.abspath(found))
    else:
        path = Path(os.path.abspath(raw))
    if not path.is_file() or not os.access(path, os.X_OK):
        raise SystemExit(f"Lean executable not found or not executable: {raw}")
    return path


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("lean", help="path to the pinned Lean binary")
    lean = resolve_lean(parser.parse_args().lean)
    verify_version(lean)
    source = PROOF.read_text(encoding="utf-8")
    result = run_lean(lean, source)
    if result.returncode != 0:
        raise SystemExit(f"Lean proof verification failed:\n{result.stdout}")
    print(result.stdout.strip())
    verify_axioms(result.stdout)
    verify_mutation_control(
        lean,
        mutate_once(source, "be16 48", "be16 47", "wrapped-key-length"),
        label="wrapped-key-length",
        expected_diagnostics=("error: unsolved goals", "be16 47 = be16 48"),
        broken_theorem="EnvelopeEncoding.equivalent",
    )
    verify_mutation_control(
        lean,
        mutate_once(source, "be16 (n / 65536)", "be16 0", "be32-high-word"),
        label="be32-high-word",
        expected_diagnostics=("error: omega could not prove the goal:",),
        broken_theorem="EnvelopeEncoding.be32_roundtrip",
    )


if __name__ == "__main__":
    main()
