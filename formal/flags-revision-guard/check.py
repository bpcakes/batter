"""Model-check the guard and require counterexamples when the history check is removed."""
import argparse
from pathlib import Path
import re
import subprocess
import tempfile

MODEL = Path(__file__).with_name("RevisionGuard.tla")
CONFIG = MODEL.with_suffix(".cfg")
HISTORY = ("ChangingWriteKeepsHistory", "NoForeignHistoryChange")


def check(jar, model, config, violation=None):
    with tempfile.TemporaryDirectory() as work:
        (Path(work) / MODEL.name).write_text(model)
        (Path(work) / CONFIG.name).write_text(config)
        result = subprocess.run(
            ["java", "-XX:+UseParallelGC", "-cp", jar, "tlc2.TLC", "-workers", "1", "RevisionGuard"],
            cwd=work, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=90)
    if violation:
        if result.returncode == 0 or f"Invariant {violation} is violated" not in result.stdout:
            raise SystemExit(f"Expected a counterexample for {violation}\n{result.stdout}")
        print(f"Guard removed: TLC found a counterexample for {violation}")
    else:
        if result.returncode:
            raise SystemExit(result.stdout)
        print(result.stdout)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("jar", type=Path, help="path to tla2tools.jar")
    jar = parser.parse_args().jar.resolve(strict=True)
    model = MODEL.read_text()
    config = CONFIG.read_text()
    required = {"TypeOK", *HISTORY}
    if not required <= set(re.findall(r"^INVARIANT\s+(\w+)\s*$", config, re.MULTILINE)):
        raise SystemExit("The checked configuration must include the type and both history invariants")
    check(jar, model, config)
    guard = "ELSE IF ~Present(w) THEN"
    if model.count(guard) != 1:
        raise SystemExit("Expected one history guard for the mutation control")
    mutant = model.replace(guard, "ELSE IF FALSE THEN")
    # TLC stops at its first counterexample. Exercise each history property independently.
    for violation in HISTORY:
        selected = "\n".join(line for line in config.splitlines()
                             if line.strip() not in {f"INVARIANT {item}" for item in HISTORY
                                                     if item != violation})
        check(jar, mutant, selected, violation)


if __name__ == "__main__":
    main()
