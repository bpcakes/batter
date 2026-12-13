"""Source-copy and bounded command support for native workspace developer tools."""
from contextlib import contextmanager
import hashlib
import os
from pathlib import Path
import shutil
import tempfile

from package import source_files
from parallel_process import render_outcomes, run_parallel

# Historical tracker data and local agent settings are not build inputs.
NOT_BUILD_INPUTS = frozenset({".beads", ".claude"})


def consumer_target(metadata):
    # All three consumers have distinct executables and run in separate batches.
    return Path(metadata["target_directory"]) / "source-consumers"


def copy_source(root, destination, *, fingerprint=None):
    root, destination = Path(root).resolve(), Path(destination).resolve()
    if destination.is_relative_to(root):
        raise ValueError("source copy must be outside the source checkout")
    destination.mkdir(parents=True)
    for path in source_files(root, NOT_BUILD_INPUTS):
        target = destination / path.relative_to(root)
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(path, target)
        if fingerprint is not None:
            fingerprint.update(path.relative_to(root).as_posix().encode() + b"\0")
            fingerprint.update(hashlib.sha256(target.read_bytes()).digest())
    if fingerprint is not None:
        # Cargo tracks the directory itself for rerun-if-changed=.sqlx and migrations.
        for directory, _, _ in os.walk(destination):
            original = (root / Path(directory).relative_to(destination)).stat()
            os.utime(directory, ns=(original.st_atime_ns, original.st_mtime_ns))
    return destination


@contextmanager
def consumer_source(root, name):
    """Give identical fresh copies the same paths for Cargo's dependency cache."""
    with tempfile.TemporaryDirectory(prefix=name + "-") as scratch:
        fingerprint = hashlib.sha256()
        source = copy_source(root, Path(scratch) / "source", fingerprint=fingerprint)
        parent = Path(scratch).parent / (name + "-" + fingerprint.hexdigest())
        try:
            parent.mkdir(mode=0o700)
        except FileExistsError:
            # Never trust or remove another invocation's copy.
            yield source
            return
        try:
            yield source.rename(parent / "source")
        finally:
            shutil.rmtree(parent)


def run(command, cwd, *, echo=False):
    outcome = run_parallel([command], cwd=cwd, timeout=1200,
                           output_limit=8 * 1024 * 1024, retain_tail=True)[0]
    if not outcome.ok or echo:
        render_outcomes(["native-source-tool"], [outcome])
    if not outcome.ok:
        raise RuntimeError("Native source tool command failed; see captured output")
    return outcome.stdout.decode()


def external_sources(metadata):
    return {(p["name"], p["version"], p["source"])
            for p in metadata["packages"] if p.get("source")}


RUNLEDGER_IDENTITIES = ("batter", "batter-core", "batter-sqlx", "batter-runledger",
                        "runledger-core", "runledger-postgres", "runledger-runtime")


def validate_consumer(metadata, source, consumer, known_sources, *,
                      required_identities=RUNLEDGER_IDENTITIES):
    source, consumer = Path(source).resolve(), Path(consumer).resolve()
    if external_sources(metadata) - known_sources:
        raise ValueError("standalone consumer changed locked external dependencies")
    for package in metadata["packages"]:
        if package.get("source") is None:
            manifest = Path(package["manifest_path"]).resolve()
            if manifest != consumer / "Cargo.toml" and not manifest.is_relative_to(source):
                raise ValueError("consumer resolved a local package outside the source copy")
    for name in required_identities:
        matches = [p for p in metadata["packages"] if p["name"] == name]
        if len(matches) != 1 or matches[0].get("source") is not None:
            raise ValueError("consumer requires one copied package identity: " + name)
