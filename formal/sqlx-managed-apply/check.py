"""Model-check migrate-then-apply, its hazards, its key assumption, and the mutation controls."""
import argparse
from pathlib import Path
import re
import subprocess
import tempfile

MODEL = Path(__file__).with_name("ManagedApply.tla")
CONFIG = MODEL.with_suffix(".cfg")
KEPT = (
    "LedgerMatchesObjects",
    "RevisionNamesOneDigest",
    "LedgerIsNewest",
    "Serialized",
    "KnownFailureNeverSentApplyCommit",
    "OkMeansCommitted",
    "MigrationRowIsNext",
    "HolderHasAcquired",
    "PooledSessionHoldsNoLock",
    "ReceiptMeansCommitted",
    "VerifierComparesOneCommit",
    "RefusalMigratesNothing",
    "RefusalPreparesNothing",
)
# The constant that models a change the code has made -> the kept properties that are
# lost without it.
ADOPTED = {
    "AuthorizeBeforeMigrate": ("RefusalMigratesNothing", "RefusalPreparesNothing"),
}
# The constant that models a proposed change -> the hazard properties that change removes.
HAZARDS = {
    "ResetOnPoolReturn": ("NoTaintInPool",),
    "RetainCommittedOutcome": ("InterruptedAckIsRetained",),
}
# Assumption constant -> (each property resting on it and the constant that restores that
# property, or None when no modeled change does; constants bounded lower for these runs).
ASSUMPTIONS = {
    "LeasedSessionMayHoldKey": ({"PooledSessionHoldsNoLock": "ResetOnPoolReturn"}, {}),
    # Key changes inside a migration multiply the interleavings: one migration is enough
    # to reach every counterexample and keeps the exhaustive runs within a CI budget.
    "MigrationMayChangeKey": (
        {
            "Serialized": None,
            "PooledSessionHoldsNoLock": "ResetOnPoolReturn",
            # A released key lets a newer release land between the early read and the apply.
            "RefusalMigratesNothing": None,
            "RefusalPreparesNothing": None,
        },
        {"MaxMigration": 1},
    ),
}
# The other initial state: a release is installed, so the verifier can hold a snapshot
# while both appliers are still to commit.
INSTALLED = "StartInstalled"
INSTALLED_WITNESS = "VerifierComparesInstalledCommit"
# What the model loses -> (text as written, text without it, properties that must then fail).
MUTATIONS = {
    "the session advisory lock": (
        "  /\\ pc[a] = \"lock\"\n  /\\ advisory \\in {Free, a}\n",
        "  /\\ pc[a] = \"lock\"\n",
        ("Serialized",),
    ),
    "the release guard": (
        "  /\\ row # NoLedger\n",
        "  /\\ FALSE\n",
        ("RevisionNamesOneDigest", "LedgerIsNewest"),
    ),
    "the wait for the verifier's lock": (
        "  /\\ ~shared\n",
        "",
        ("VerifierComparesOneCommit",),
    ),
    "the CommitUnconfirmed classification": (
        '[] pc[a] \\in {"commit", "ack"} -> "commit_unconfirmed"',
        '[] pc[a] \\in {"commit", "ack"} -> "statement"',
        ("KnownFailureNeverSentApplyCommit",),
    ),
    "the wait for the COMMIT acknowledgement": (
        "  /\\ pc[a] = \"ack\"\n  /\\ flight[a] = \"committed\"\n",
        "  /\\ pc[a] = \"ack\"\n",
        ("OkMeansCommitted",),
    ),
    "the advisory unlock before pool return": (
        "  /\\ held' = [held EXCEPT ![a] = @ - 1]\n  /\\ advisory' = IF held[a] = 1 THEN Free ELSE a\n",
        "  /\\ UNCHANGED <<held, advisory>>\n",
        ("PooledSessionHoldsNoLock",),
    ),
}


def run(jar, model, config):
    with tempfile.TemporaryDirectory() as work:
        (Path(work) / MODEL.name).write_text(model)
        (Path(work) / CONFIG.name).write_text(config)
        return subprocess.run(
            ["java", "-XX:+UseParallelGC", "-cp", jar, "tlc2.TLC", "-workers", "auto", "ManagedApply"],
            cwd=work, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=600)


def holds(jar, model, config, label):
    result = run(jar, model, config)
    if result.returncode or "No error has been found" not in result.stdout:
        raise SystemExit(f"{label}: expected every property to hold\n{result.stdout}")
    states = re.search(r"(\d+) distinct states found, 0 states left", result.stdout)
    print(f"{label}: all properties hold ({states.group(1) if states else '?'} distinct states)")


def violated(jar, model, config, violation, label):
    result = run(jar, model, config)
    if result.returncode == 0 or f"Invariant {violation} is violated" not in result.stdout:
        raise SystemExit(f"{label}: expected a counterexample for {violation}\n{result.stdout}")
    print(f"{label}: TLC found a counterexample for {violation}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("jar", type=Path, help="path to tla2tools.jar")
    jar = parser.parse_args().jar.resolve(strict=True)
    model = MODEL.read_text()
    config = CONFIG.read_text()
    checked = set(re.findall(r"^INVARIANT\s+(\w+)\s*$", config, re.MULTILINE))
    if checked != {"TypeOK", *KEPT}:
        raise SystemExit("The checked configuration must name the type and every kept property")
    for constant in (*HAZARDS, *ASSUMPTIONS, INSTALLED):
        if len(re.findall(rf"^\s*{constant} = FALSE\s*$", config, re.MULTILINE)) != 1:
            raise SystemExit(f"The checked configuration must set {constant} = FALSE")
    for constant in ADOPTED:
        if len(re.findall(rf"^\s*{constant} = TRUE\s*$", config, re.MULTILINE)) != 1:
            raise SystemExit(f"The checked configuration must set {constant} = TRUE")
    setup = "\n".join(line for line in config.splitlines() if not line.startswith("INVARIANT"))

    def only(setup, *properties):
        return setup + "".join(f"\nINVARIANT {name}" for name in ("TypeOK", *properties)) + "\n"

    holds(jar, model, config, "Code as written")
    # TLC stops at its first counterexample. Exercise each property independently.
    hazards = [hazard for removed in HAZARDS.values() for hazard in removed]
    for hazard in hazards:
        violated(jar, model, only(setup, hazard), hazard, "Code as written")
    def enable(setup, *constants):
        for constant in constants:
            setup = setup.replace(f"{constant} = FALSE", f"{constant} = TRUE")
        return setup

    # A change the code has made must be what keeps its properties.
    for constant, lost in ADOPTED.items():
        before = setup.replace(f"{constant} = TRUE", f"{constant} = FALSE")
        for violation in lost:
            violated(jar, model, only(before, violation), violation, f"Without {constant}")
    # Each proposed change must remove its own hazard without help from the others.
    for constant, removed in HAZARDS.items():
        holds(jar, model, only(enable(setup, constant), *KEPT, *removed), f"With only {constant}")
    holds(jar, model, only(enable(setup, *HAZARDS), *KEPT, *hazards), "With the two changes")
    installed = enable(setup, INSTALLED)
    holds(jar, model, only(installed, *KEPT, INSTALLED_WITNESS), "From an installed release")
    holds(jar, model, only(enable(installed, *HAZARDS), *KEPT, *hazards),
          "From an installed release, with the two changes")
    for assumption, (resting, bounds) in ASSUMPTIONS.items():
        dropped = enable(setup, assumption)
        for constant, bound in bounds.items():
            if len(re.findall(rf"^\s*{constant} = \d+\s*$", dropped, re.MULTILINE)) != 1:
                raise SystemExit(f"Expected one numeric bound for {constant}")
            dropped = re.sub(rf"{constant} = \d+", f"{constant} = {bound}", dropped)
            assumption = f"{assumption} ({constant} = {bound})"
        for violation in resting:
            violated(jar, model, only(dropped, violation), violation, f"With {assumption}")
        # Nothing else may break, on the code's own pool-return path, when it is dropped.
        holds(jar, model, only(dropped, *(name for name in KEPT if name not in resting)),
              f"With {assumption}, apart from {', '.join(sorted(resting))}")
        restoring = sorted({constant for constant in resting.values() if constant})
        lost = {violation for violation, constant in resting.items() if constant is None}
        holds(jar, model,
              only(enable(dropped, *restoring), *(name for name in KEPT if name not in lost)),
              f"With {assumption} and {', '.join(restoring)}"
              + (f", apart from {', '.join(sorted(lost))}" if lost else ""))
    for lost, (written, without, violations) in MUTATIONS.items():
        if model.count(written) != 1:
            raise SystemExit(f"Expected one place that models {lost}")
        mutant = model.replace(written, without)
        for violation in violations:
            violated(jar, mutant, only(setup, violation), violation, f"Without {lost}")
    # The verifier's lock must also matter while both appliers are still to commit: the
    # witness has to compare the snapshot of the installed release itself.
    written, without, _ = MUTATIONS["the wait for the verifier's lock"]
    violated(jar, model.replace(written, without), only(installed, INSTALLED_WITNESS),
             INSTALLED_WITNESS,
             "From an installed release, without the wait for the verifier's lock")


if __name__ == "__main__":
    main()
