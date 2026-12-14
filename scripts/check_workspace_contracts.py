"""Verify Cargo ownership, the workspace MSRV and append-only migration history."""
import argparse
from collections import Counter
import json
import os
from pathlib import Path
import re
import subprocess

ROOT = Path(__file__).resolve().parents[1]
READERS = Path("scripts/migration_readers.json")


def toolchain_channel(path):
    try:
        import tomllib
    except ModuleNotFoundError:
        # The local gate also supports Python 3.9/3.10. Rustup parses this
        # file on Cargo dispatch; only the project's literal version is needed.
        section = ""
        for line in path.read_text().splitlines():
            field = line.partition("#")[0].strip()
            if field.startswith("["):
                section = field
            match = re.fullmatch(r"""channel\s*=\s*(["'])(\d+\.\d+\.\d+)\1""", field)
            if section == "[toolchain]" and match:
                return match[2]
        raise ValueError(f"{path}: expected a pinned [toolchain] channel")
    with path.open("rb") as stream:
        return tomllib.load(stream)["toolchain"]["channel"]


def manifest_errors(packages, channel, readers=()):
    errors = []
    workspace = {package["name"] for package in packages}
    remaining = set(readers)
    for package in packages:
        name = package["name"]
        directory = Path(package["manifest_path"]).relative_to(ROOT).parent
        area = directory.parts[0]
        if directory in remaining:
            remaining.remove(directory)
            build = any("custom-build" in target["kind"] for target in package["targets"])
            dependency = any(dep["name"] == "batter-migrations" and dep["kind"] == "build"
                             for dep in package["dependencies"])
            if not build or not dependency:
                errors.append(f"{name}: migration readers need a build script and batter-migrations build dependency")
        if package["rust_version"] != channel:
            errors.append(f"{name}: rust-version must match rust-toolchain.toml ({channel})")
        for dep in package["dependencies"]:
            target = dep["name"]  # Cargo reports the package identity even for renamed deps.
            if dep["kind"] == "dev":
                continue
            related = target in workspace or target == "batter" or target.startswith(("batter-", "runlimit-", "runledger-"))
            if not related:
                continue
            if name in {"batter-core", "batter-migrations", "batter-test-support"}:
                errors.append(f"{name} cannot depend on {target}")
            elif name == "batter-cli" and target != "batter-migrations":
                errors.append(f"{name} may depend only on batter-migrations")
            elif name == "batter-outbound-http":
                if target != "batter-core" or not dep["optional"] or dep["kind"] is not None:
                    errors.append(f"{name}: only the optional batter-core operation bridge is allowed")
            elif name == "batter-at-rest" and target != "batter-core":
                errors.append(f"{name} may depend only on batter-core")
            elif target == "batter" and area in {"crates", "runledger", "runlimit"}:
                errors.append(f"{name} cannot depend on the facade")
            elif name.startswith("runlimit-") and target.startswith("batter-") and target != "batter-core":
                errors.append(f"{name} may depend only on batter-core among Batter packages")
    for directory in sorted(remaining):
        errors.append(f"{directory}: declared migration reader is not a workspace package")
    return errors


def git(root, *args):
    return subprocess.check_output(["git", *args], cwd=root)


def read_tree_blob(root, rev, relative):
    if rev is None:
        path = root / relative
        if path.is_symlink() or not path.is_file():
            return None
        return path.read_bytes()
    entry = git(root, "--literal-pathspecs", "ls-tree", "-z", rev, "--", relative.as_posix())
    if not entry.startswith((b"100644 blob ", b"100755 blob ")):
        return None
    oid = entry.partition(b"\t")[0].split()[2].decode()
    return git(root, "cat-file", "blob", oid)


def migration_readers(root, rev):
    data = read_tree_blob(root, rev, READERS)
    if data is None:
        return {}

    def workspace_path(value):
        path = Path(value)
        if path.is_absolute() or ".." in path.parts or path.as_posix() != value:
            raise ValueError(f"{READERS}: expected a normalized workspace path, got {value!r}")
        return path

    readers = {}
    for bundle, packages in json.loads(data).items():
        if not isinstance(packages, list) or not packages:
            raise ValueError(f"{READERS}: {bundle} needs a reader package")
        readers[workspace_path(bundle)] = {workspace_path(path) for path in packages}
    return readers


def migration_bundle(path, declared):
    # Only direct SQL children belong to a bundle. Everything below its
    # reserved history paths is subject to verification, even nested extras.
    def is_bundle(directory):
        return directory in declared or directory.name == "migrations" or directory.name.endswith("-migrations")

    for parent in path.parents:
        if parent.name in {"history", "history.json"} and is_bundle(parent.parent):
            return parent.parent
    return path.parent if is_bundle(path.parent) else None


def verify_adopted_bundle(root, bundle, base, at=None):
    command = [
        "cargo", "run", "--quiet", "--locked",
        "--manifest-path", str(ROOT / "Cargo.toml"),
        "-p", "batter-cli", "--bin", "batter", "--",
        "migrations", "verify", "--dir", bundle.as_posix(), "--base", base,
    ]
    if at is not None:
        command.extend(["--at", at])
    # Git needs cwd=root, where rustup cannot see this checkout's rust-toolchain.toml.
    env = {"RUSTUP_TOOLCHAIN": toolchain_channel(ROOT / "rust-toolchain.toml"), **os.environ}
    result = subprocess.run(command, cwd=root, env=env, capture_output=True, text=True, check=False)
    if result.returncode != 0:
        detail = (result.stderr or result.stdout).strip() or f"exit status {result.returncode}"
        return f"{bundle.as_posix()}: {detail}"
    return None


def changes(root, base, at):
    args = ["diff", "--no-renames", "--name-status", "-z", "--diff-filter=AMDT", base]
    if at is not None:
        args.append(at)
    fields = iter(git(root, *args, "--").decode().split("\0")[:-1])
    changed = {Path(name): status for status, name in zip(fields, fields)}
    if at is None:
        for name in git(root, "ls-files", "--others", "--exclude-standard", "-z").decode().split("\0"):
            if name:
                changed.setdefault(Path(name), "A")
    return changed


def history_errors(root, base, verify_adopted=verify_adopted_bundle, *, at=None):
    changed = changes(root, base, at)
    before = migration_readers(root, base)
    current = migration_readers(root, at)
    declared = before.keys() | current.keys()
    errors = []
    adopted = set()
    for bundle in sorted(declared):
        inventory = bundle / "history.json"
        if bundle not in current:
            errors.append(f"{bundle}: cannot remove an adopted migration reader")
            continue
        data = read_tree_blob(root, at, inventory)
        if data is None:
            errors.append(f"{bundle}: migration reader requires a regular history.json")
        elif bundle in before and read_tree_blob(root, base, inventory) is not None:
            adopted.add(bundle)
        else:
            try:
                initial = json.loads(data)
            except ValueError:
                initial = None
            if initial != {"format": 1, "packs": []} or type(initial["format"]) is not int:
                errors.append(f"{inventory}: adopt the reader with an empty format-1 inventory before packing")

    verify = set()
    for path, status in changed.items():
        bundle = migration_bundle(path, declared)
        if bundle is None:
            continue
        relative = path.relative_to(bundle)
        if relative.parts[0] in {"history", "history.json"}:
            if status == "A" and relative == Path("history.json") and bundle in current:
                continue
            if bundle not in adopted:
                errors.append(f"{path}: migration history changed without an adopted batter-migrations reader")
                continue
        elif path.suffix != ".sql" or status == "A":
            continue
        elif bundle not in adopted:
            errors.append(f"{path}: published migration changed; add a forward migration")
            continue
        verify.add(bundle)

    for bundle in sorted(verify):
        error = verify_adopted(root, bundle, base, at)
        if error:
            errors.append(error)
    inventory = Path("runlimit/upstream-assets.json")
    if inventory in changed and changed[inventory] != "A":
        previous = json.loads(read_tree_blob(root, base, inventory))
        data = read_tree_blob(root, at, inventory)
        retained = json.loads(data) if data is not None else {}
        if Counter(previous.values()) - Counter(retained.values()):
            errors.append(f"{inventory}: imported asset digests must survive relocation")
    return errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", help="exact comparison commit; defaults to the merge base with origin/master")
    parser.add_argument("--at", help="exact committed candidate revision; defaults to the working tree")
    args = parser.parse_args()
    base = args.base or git(ROOT, "merge-base", "HEAD", "origin/master").decode().strip()
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1", "--no-deps"], cwd=ROOT))
    channel = toolchain_channel(ROOT / "rust-toolchain.toml")
    readers = migration_readers(ROOT, args.at)
    packages = {package for group in readers.values() for package in group}
    errors = manifest_errors(metadata["packages"], channel, packages) + history_errors(ROOT, base, at=args.at)
    if errors:
        raise SystemExit("\n".join(errors))
    target = f"{base}..{args.at}" if args.at else base
    print(f"Verified {len(metadata['packages'])} package manifests and migration history against {target}")


if __name__ == "__main__":
    main()
