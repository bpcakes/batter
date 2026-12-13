"""Verify Cargo ownership, the workspace MSRV and append-only migration history."""
import argparse
from collections import Counter
import json
from pathlib import Path
import re
import subprocess

ROOT = Path(__file__).resolve().parents[1]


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


def manifest_errors(packages, channel):
    errors = []
    for package in packages:
        name = package["name"]
        area = Path(package["manifest_path"]).relative_to(ROOT).parts[0]
        if package["rust_version"] != channel:
            errors.append(f"{name}: rust-version must match rust-toolchain.toml ({channel})")
        for dep in package["dependencies"]:
            target = dep["name"]  # Cargo reports the package identity even for renamed deps.
            if dep["kind"] == "dev":
                continue
            related = target == "batter" or target.startswith(("batter-", "runlimit-", "runledger-"))
            if not related:
                continue
            if name in {"batter-core", "batter-test-support"}:
                errors.append(f"{name} cannot depend on {target}")
            elif name == "batter-outbound-http":
                if target != "batter-core" or not dep["optional"] or dep["kind"] is not None:
                    errors.append(f"{name}: only the optional batter-core operation bridge is allowed")
            elif name == "batter-at-rest" and target != "batter-core":
                errors.append(f"{name} may depend only on batter-core")
            elif target == "batter" and area in {"crates", "runledger", "runlimit"}:
                errors.append(f"{name} cannot depend on the facade")
            elif name.startswith("runlimit-") and target.startswith("batter-") and target != "batter-core":
                errors.append(f"{name} may depend only on batter-core among Batter packages")
    return errors


def git(root, *args):
    return subprocess.check_output(["git", *args], cwd=root)


def migration_bundle(path):
    for index in range(len(path.parts) - 2, -1, -1):
        part = path.parts[index]
        if part == "migrations" or part.endswith("-migrations"):
            return Path(*path.parts[:index + 1])
    return None


def has_base_inventory(root, base, bundle):
    target = f"{base}:{(bundle / 'history.json').as_posix()}"
    return subprocess.run(
        ["git", "cat-file", "-e", target],
        cwd=root,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    ).returncode == 0


def is_adopted_bundle(root, base, bundle):
    inventory = root / bundle / "history.json"
    return inventory.exists() or inventory.is_symlink() or has_base_inventory(root, base, bundle)


def verify_adopted_bundle(root, bundle, base):
    command = [
        "cargo", "run", "--quiet", "--locked",
        "--manifest-path", str(ROOT / "Cargo.toml"),
        "-p", "batter-cli", "--bin", "batter", "--",
        "migrations", "verify", "--dir", bundle.as_posix(), "--base", base,
    ]
    result = subprocess.run(command, cwd=root, capture_output=True, text=True, check=False)
    if result.returncode != 0:
        detail = (result.stderr or result.stdout).strip() or f"exit status {result.returncode}"
        return f"{bundle.as_posix()}: {detail}"
    return None


def history_errors(root, base, verify_adopted=verify_adopted_bundle):
    # Disable rename detection so moving or replacing an applied file reports
    # the original path. Compare the working tree, including staged changes.
    changed = git(root, "diff", "--no-renames", "--name-only", "-z",
                  "--diff-filter=MDT", base, "--").decode().split("\0")
    errors = []
    adopted = {}
    adopted_bundles = set()
    for name in filter(None, changed):
        path = Path(name)
        bundle = migration_bundle(path)
        if bundle is None:
            continue
        relative = path.relative_to(bundle).parts
        is_history_asset = relative == ("history.json",) or (len(relative) >= 2 and relative[0] == "history")
        if path.suffix != ".sql" and not is_history_asset:
            continue
        if bundle not in adopted:
            adopted[bundle] = is_adopted_bundle(root, base, bundle)
        if adopted[bundle]:
            adopted_bundles.add(bundle)
        elif path.suffix == ".sql":
            errors.append(f"{name}: published migration changed; add a forward migration")
    for bundle in sorted(adopted_bundles):
        error = verify_adopted(root, bundle, base)
        if error:
            errors.append(error)
    inventory = "runlimit/upstream-assets.json"
    if inventory in changed:
        previous = json.loads(git(root, "show", f"{base}:{inventory}"))
        current = root / inventory
        retained = json.loads(current.read_bytes()) if current.is_file() else {}
        # A retired statement may move under provenance/ with identical bytes.
        if Counter(previous.values()) - Counter(retained.values()):
            errors.append(f"{inventory}: imported asset digests must survive relocation")
    return errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", help="exact comparison commit; defaults to the merge base with origin/master")
    args = parser.parse_args()
    base = args.base or git(ROOT, "merge-base", "HEAD", "origin/master").decode().strip()
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1", "--no-deps"], cwd=ROOT))
    channel = toolchain_channel(ROOT / "rust-toolchain.toml")
    errors = manifest_errors(metadata["packages"], channel) + history_errors(ROOT, base)
    if errors:
        raise SystemExit("\n".join(errors))
    print(f"Verified {len(metadata['packages'])} package manifests and migration history against {base}")


if __name__ == "__main__":
    main()
