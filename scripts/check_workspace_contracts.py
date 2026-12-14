"""Verify Cargo ownership, the workspace MSRV and append-only migration history."""
import argparse
from collections import Counter
import json
from pathlib import Path
import re
import subprocess

ROOT = Path(__file__).resolve().parents[1]
RAW_STRING = re.compile(r'(?:br|r)(#*)"')
# Match complete character literals, as check_package.py does, so lifetimes still expose later quotes.
CHAR_LITERAL = re.compile(r"'(?:\\(?:u\{[0-9A-Fa-f_]+\}|x[0-9A-Fa-f]{2}|.)|[^'\\\n])'")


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
    # SQLx reads one flat directory and packs sit directly in its history/, so an
    # ancestor such as a crate named *-migrations never owns files nested below it.
    bundle = path.parent.parent if path.parent.name == "history" else path.parent
    if bundle.name == "migrations" or bundle.name.endswith("-migrations"):
        return bundle
    return None


def load_toml(data):
    try:
        import tomllib
    except ModuleNotFoundError:
        return None
    return tomllib.loads(data.decode("utf-8"))


def read_tree_blob(root, rev, relative):
    if rev is None:
        path = root / relative
        if path.is_symlink() or not path.is_file():
            return None
        return path.read_bytes()
    posix = relative.as_posix()
    listed = subprocess.run(
        ["git", "ls-tree", "-z", rev, "--", posix],
        cwd=root,
        capture_output=True,
        check=False,
    )
    if listed.returncode != 0 or not listed.stdout:
        return None
    entry = listed.stdout.split(b"\0", 1)[0]
    if not (entry.startswith(b"100644 blob ") or entry.startswith(b"100755 blob ")):
        return None
    return git(root, "show", f"{rev}:{posix}")


def iter_crate_rust_sources(root, rev, crate_dir):
    if rev is None:
        base = root / crate_dir
        if not base.is_dir():
            return
        for path in sorted(base.rglob("*.rs")):
            rel = path.relative_to(base)
            if "target" in rel.parts or path.is_symlink() or not path.is_file():
                continue
            yield rel, path.read_text(encoding="utf-8", errors="ignore")
        return
    target = crate_dir.as_posix()
    args = ["ls-tree", "-rz", rev]
    if target != ".":
        args.extend(["--", target])
    listed = subprocess.run(["git", *args], cwd=root, capture_output=True, check=False)
    if listed.returncode != 0:
        return
    for entry in filter(None, listed.stdout.split(b"\0")):
        metadata, _, raw_name = entry.partition(b"\t")
        if not (metadata.startswith(b"100644 blob ") or metadata.startswith(b"100755 blob ")):
            continue
        try:
            name = raw_name.decode("utf-8")
        except UnicodeDecodeError:
            continue
        if not name.endswith(".rs"):
            continue
        path = Path(name)
        rel = path if target == "." else path.relative_to(crate_dir)
        if "target" in rel.parts:
            continue
        yield rel, git(root, "show", f"{rev}:{name}").decode("utf-8", errors="ignore")


def strip_rust_comments(text):
    out = []
    i = 0
    length = len(text)
    while i < length:
        if text.startswith("//", i):
            end = text.find("\n", i)
            i = length if end < 0 else end
            continue
        if text.startswith("/*", i):
            depth = 1
            i += 2
            while i < length and depth:
                if text.startswith("/*", i):
                    depth += 1
                    i += 2
                elif text.startswith("*/", i):
                    depth -= 1
                    i += 2
                else:
                    i += 1
            out.append(" ")
            continue
        raw = RAW_STRING.match(text, i)
        if raw:
            end_marker = '"' + raw.group(1)
            end = text.find(end_marker, raw.end())
            stop = length if end < 0 else end + len(end_marker)
            out.append(text[i:stop])
            i = stop
            continue
        char = CHAR_LITERAL.match(text, i)
        if char:
            out.append(char.group())
            i = char.end()
            continue
        if text[i] == '"':
            start = i
            i += 1
            while i < length:
                if text[i] == "\\":
                    i += 2
                elif text[i] == '"':
                    i += 1
                    break
                else:
                    i += 1
            out.append(text[start:i])
            continue
        out.append(text[i])
        i += 1
    return "".join(out)


def rust_string(group):
    return rf'(?:"(?P<{group}>[^"]*)"|r(?P<{group}_hashes>#*)"(?P<{group}_raw>.*?)"(?P={group}_hashes))'


def string_value(match, group):
    plain = match[group]
    return plain if plain is not None else match[f"{group}_raw"]


def is_package_manifest(manifest_bytes):
    parsed = load_toml(manifest_bytes)
    if parsed is not None:
        return "package" in parsed
    return any(
        line.partition("#")[0].strip() == "[package]"
        for line in manifest_bytes.decode("utf-8", errors="ignore").splitlines()
    )


def has_batter_migrations_build_dep(manifest_bytes):
    parsed = load_toml(manifest_bytes)
    if parsed is not None:
        if "package" not in parsed:
            return False
        tables = [parsed.get("build-dependencies") or {}]
        for target in (parsed.get("target") or {}).values():
            if isinstance(target, dict):
                tables.append(target.get("build-dependencies") or {})
        return any(
            name == "batter-migrations"
            or (isinstance(spec, dict) and spec.get("package") == "batter-migrations")
            for table in tables
            for name, spec in table.items()
        )
    section = ""
    has_package = False
    has_dep = False
    for line in manifest_bytes.decode("utf-8", errors="ignore").splitlines():
        field = line.partition("#")[0].strip()
        if field.startswith("["):
            section = field
            if section == "[package]":
                has_package = True
            continue
        if section == "[build-dependencies]" or section.endswith(".build-dependencies]"):
            if re.match(r"^batter-migrations\b", field) or re.search(
                r'\bpackage\s*=\s*["\']batter-migrations["\']', field
            ):
                has_dep = True
    return has_package and has_dep


def manifest_build_script(manifest_bytes):
    parsed = load_toml(manifest_bytes)
    if parsed is not None:
        build = parsed.get("package", {}).get("build")
        if build is False:
            return None
        return Path(build) if isinstance(build, str) else Path("build.rs")
    section = ""
    for line in manifest_bytes.decode("utf-8", errors="ignore").splitlines():
        field = line.partition("#")[0].strip()
        if field.startswith("["):
            section = field
            continue
        if section == "[package]":
            if re.fullmatch(r"build\s*=\s*false", field):
                return None
            match = re.fullmatch(r"""build\s*=\s*["']([^"']+)["']""", field)
            if match:
                return Path(match[1])
    return Path("build.rs")


def normalize_rel(path_str):
    parts = [part for part in Path(path_str).parts if part != "."]
    return Path(*parts).as_posix() if parts else "."


def crate_root_for_bundle(root, rev, bundle):
    for candidate in (bundle.parent, *bundle.parent.parents):
        manifest = read_tree_blob(root, rev, candidate / "Cargo.toml")
        if manifest is not None and is_package_manifest(manifest):
            return candidate, manifest
    return None, None


def has_embedded_reader(root, rev, bundle):
    crate_dir, manifest = crate_root_for_bundle(root, rev, bundle)
    if crate_dir is None or not has_batter_migrations_build_dep(manifest):
        return False
    build_rel = manifest_build_script(manifest)
    if build_rel is None:
        return False
    build_bytes = read_tree_blob(root, rev, crate_dir / build_rel)
    if build_bytes is None:
        return False
    expected = normalize_rel(bundle.relative_to(crate_dir).as_posix())
    build_code = strip_rust_comments(build_bytes.decode("utf-8", errors="ignore"))
    call = r"\bbatter_migrations\s*::\s*embed"
    if re.search(r"\buse\s+batter_migrations\s*::\s*(?:\{[^}]*\bembed\b[^}]*\}|embed\b)", build_code):
        call = r"\bembed"
    arguments = rf"{call}\s*\(\s*{rust_string('path')}\s*,\s*{rust_string('name')}"
    names = {
        string_value(match, "name")
        for match in re.finditer(arguments, build_code, re.DOTALL)
        if normalize_rel(string_value(match, "path")) == expected
    }
    if not names:
        return False
    direct = rf"\bmigrate\s*!\s*[(\[{{]\s*(?:{rust_string('path')}\s*)?[)\]}}]"
    included = False
    for rel, source in iter_crate_rust_sources(root, rev, crate_dir):
        if rel == build_rel:
            continue
        code = strip_rust_comments(source)
        for match in re.finditer(direct, code, re.DOTALL):
            target = string_value(match, "path")
            if normalize_rel("migrations" if target is None else target) == expected:
                return False
        # The generated expression must replace the direct macro, as the reader README shows.
        included = included or any(
            re.search(rf'\binclude\s*!\s*\([^;]*"/{re.escape(name)}\.rs"', code) for name in names
        )
    return included


def is_adopted_bundle(root, base, bundle, at=None):
    if read_tree_blob(root, base, bundle / "history.json") is None:
        return False
    return has_embedded_reader(root, base, bundle) and has_embedded_reader(root, at, bundle)


def verify_adopted_bundle(root, bundle, base, at=None):
    command = [
        "cargo", "run", "--quiet", "--locked",
        "--manifest-path", str(ROOT / "Cargo.toml"),
        "-p", "batter-cli", "--bin", "batter", "--",
        "migrations", "verify", "--dir", bundle.as_posix(), "--base", base,
    ]
    if at is not None:
        command.extend(["--at", at])
    result = subprocess.run(command, cwd=root, capture_output=True, text=True, check=False)
    if result.returncode != 0:
        detail = (result.stderr or result.stdout).strip() or f"exit status {result.returncode}"
        return f"{bundle.as_posix()}: {detail}"
    return None


def history_errors(root, base, verify_adopted=verify_adopted_bundle, *, at=None):
    # Disable rename detection so moving or replacing an applied file reports
    # the original path. Without --at, compare the working tree including staged changes.
    diff_args = ["diff", "--no-renames", "--name-only", "-z", "--diff-filter=MDT", base]
    if at is not None:
        diff_args.append(at)
    diff_args.append("--")
    changed = git(root, *diff_args).decode().split("\0")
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
            adopted[bundle] = is_adopted_bundle(root, base, bundle, at=at)
        if adopted[bundle]:
            adopted_bundles.add(bundle)
        elif path.suffix == ".sql":
            errors.append(f"{name}: published migration changed; add a forward migration")
        else:
            errors.append(f"{name}: migration history changed without an adopted batter-migrations reader")
    for bundle in sorted(adopted_bundles):
        error = verify_adopted(root, bundle, base, at)
        if error:
            errors.append(error)
    inventory = "runlimit/upstream-assets.json"
    if inventory in changed:
        previous = json.loads(git(root, "show", f"{base}:{inventory}"))
        current = read_tree_blob(root, at, Path(inventory))
        retained = json.loads(current) if current is not None else {}
        # A retired statement may move under provenance/ with identical bytes.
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
    errors = manifest_errors(metadata["packages"], channel) + history_errors(ROOT, base, at=args.at)
    if errors:
        raise SystemExit("\n".join(errors))
    target = f"{base}..{args.at}" if args.at else base
    print(f"Verified {len(metadata['packages'])} package manifests and migration history against {target}")


if __name__ == "__main__":
    main()
