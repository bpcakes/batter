"""Check the Lean envelope-encoding proof, its axiom set, and mutation controls."""
import argparse
from pathlib import Path
import re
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
}
AXIOM_LINE = re.compile(r"^'([^']+)' depends on axioms: \[([^\]]*)\]\s*$")
NO_AXIOM_LINE = re.compile(r"^'([^']+)' does not depend on any axioms\s*$")


def run_lean(lean: Path, source: str, *, expect_failure: str | None = None) -> str:
    with tempfile.TemporaryDirectory(prefix="batter-lean-check-") as work:
        path = Path(work) / PROOF.name
        path.write_text(source, encoding="utf-8")
        result = subprocess.run(
            [str(lean), "-DwarningAsError=true", str(path)],
            cwd=work,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=120,
        )
    if expect_failure is not None:
        if result.returncode == 0:
            raise SystemExit(f"Mutation control '{expect_failure}' unexpectedly succeeded:\n{result.stdout}")
        print(f"Mutation control '{expect_failure}' rejected as expected")
        return result.stdout
    if result.returncode != 0:
        raise SystemExit(f"Lean proof verification failed:\n{result.stdout}")
    return result.stdout


def verify_version(lean: Path) -> None:
    expected_tag = TOOLCHAIN.read_text(encoding="utf-8").strip()
    match = re.fullmatch(r"leanprover/lean4:v([0-9]+\.[0-9]+\.[0-9]+)", expected_tag)
    if not match:
        raise SystemExit(f"Unexpected lean-toolchain format: {expected_tag!r}")
    expected_version = match.group(1)
    result = subprocess.run(
        [str(lean), "--version"],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        timeout=30,
    )
    if result.returncode != 0 or f"version {expected_version}" not in result.stdout:
        raise SystemExit(
            f"Expected Lean version {expected_version} (from lean-toolchain), got:\n{result.stdout}"
        )
    print(result.stdout.strip())


def verify_axioms(output: str) -> None:
    seen: dict[str, set[str]] = {}
    for line in output.splitlines():
        if match := AXIOM_LINE.match(line):
            theorem, raw = match.group(1), match.group(2).strip()
            axioms = {item.strip() for item in raw.split(",") if item.strip()}
            seen[theorem] = axioms
        elif match := NO_AXIOM_LINE.match(line):
            seen[match.group(1)] = set()
    missing = REQUIRED_THEOREMS - set(seen)
    if missing:
        raise SystemExit(f"Missing #print axioms output for: {sorted(missing)}\n{output}")
    for theorem, axioms in sorted(seen.items()):
        unexpected = axioms - ALLOWED_AXIOMS
        if unexpected:
            raise SystemExit(f"Theorem {theorem} uses disallowed axioms: {sorted(unexpected)}")
    print(f"Verified {len(seen)} theorems against standard axiom allowlist {sorted(ALLOWED_AXIOMS)}")


def mutate_once(source: str, old: str, new: str, label: str) -> str:
    if source.count(old) != 1:
        raise SystemExit(f"Expected exactly one occurrence of {old!r} for mutation '{label}'")
    return source.replace(old, new, 1)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("lean", type=Path, help="path to the pinned Lean binary")
    lean = parser.parse_args().lean.resolve(strict=True)
    verify_version(lean)
    source = PROOF.read_text(encoding="utf-8")
    output = run_lean(lean, source)
    print(output.strip())
    verify_axioms(output)
    run_lean(
        lean,
        mutate_once(source, "be16 48", "be16 47", "wrapped-key-length"),
        expect_failure="wrapped-key-length",
    )
    run_lean(
        lean,
        mutate_once(source, "be16 (n / 65536)", "be16 0", "be32-high-word"),
        expect_failure="be32-high-word",
    )


if __name__ == "__main__":
    main()
