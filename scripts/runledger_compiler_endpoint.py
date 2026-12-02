"""Bind live SQLx preparation to the PostgreSQL settings checked by psql."""
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile


# Build scripts are host programs launched by Cargo, including on cross builds.
# Consult Cargo for the merged settings without invoking a target runner.
BUILD_SCRIPT = """\
use std::{path::Path, process::Command};

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let ok = Command::new(root.join("python"))
        .args(["-I", "-S"]).arg(root.join("observe.py")).arg("observe")
        .current_dir(root).status().expect("Cargo settings observer").success();
    assert!(ok, "Cargo settings observer failed");
}
"""


def is_client_variable(name):
    """Whether a PG* name is one a PostgreSQL client could read.

    libpq documents only PG followed by a letter (PGHOST, PGCONNECT_TIMEOUT,
    ...) and SQLx reads a subset of those. The server's PGDATA and PG_-prefixed
    names such as the client tools' PG_COLOR are read by no client; any other
    PG name counts, including one a later SQLx release starts reading.
    """
    return name.startswith("PG") and name != "PGDATA" and not name.startswith("PG_")


def path_from_utf8(text):
    """Convert a UTF-8 JSON path string to a filesystem Path, including under C locales."""
    return Path(os.fsdecode(text.encode("utf-8")))


def utf8_from_path(path):
    """Convert a filesystem Path to a UTF-8 string for JSON/TOML, including under C locales."""
    return os.fsencode(path).decode("utf-8")


def is_truthy_sqlx_bool(value):
    """Match sqlx-macros-core's truthiness rule for SQLX_OFFLINE."""
    return value is not None and value.lower() in (b"true", b"1")


def endpoint_signature(salt):
    actual = os.environb.get(b"DATABASE_URL")
    digest = hashlib.sha256(salt + actual).hexdigest() if actual is not None else None
    pg_names = sorted(name for name in os.environ if is_client_variable(name))
    has_offline_dir = b"SQLX_OFFLINE_DIR" in os.environb
    return pg_names, digest, has_offline_dir


def observe():
    if any(os.environ.get(name) for name in ("RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER")):
        Path("wrapped").touch()
        return
    # An opaque compiler or cache can bypass a check placed outside it.
    # Use Cargo's selected native rustc directly after checking each invocation.
    selected = shutil.which(os.environ["RUSTC"])
    sysroot = subprocess.check_output([selected, "--print", "sysroot"]).rstrip(b"\n")
    compiler = Path(os.fsdecode(sysroot)) / "bin" / "rustc"
    rustup = shutil.which("rustup")
    if not (compiler.is_file() and (os.path.samefile(selected, compiler)
                                    or (rustup and os.path.samefile(selected, rustup)))):
        Path("wrapped").touch()
        return
    names, digest, has_offline_dir = endpoint_signature(Path("salt").read_bytes())
    Path("answer").write_text(
        json.dumps([names, digest, has_offline_dir, utf8_from_path(compiler)]),
        encoding="ascii",
    )


def refresh_build_root(workspace):
    """Ask Cargo for the original workspace's effective intermediate build directory."""
    from parallel_process import run_parallel

    result, = run_parallel([["cargo", "metadata", "--format-version=1", "--no-deps", "--offline", "--locked"]],
                           cwd=workspace, timeout=60, output_limit=8 * 1024 * 1024)
    if not result.ok:
        raise ValueError("could not resolve the Cargo workspace build directory")
    # A conventional target subtree also keeps refresh artifacts out of source
    # copies when the configured build directory lives inside the checkout.
    build = path_from_utf8(json.loads(result.stdout)["build_directory"]) / "runledger-prepare" / "target"
    build.mkdir(parents=True, exist_ok=True)
    return build


def cargo_build_config(directory):
    # Cargo can configure intermediate artifacts independently of --target-dir.
    text = "build.build-dir=" + json.dumps(utf8_from_path(directory), ensure_ascii=False)
    return os.fsdecode(text.encode("utf-8"))


def cargo_compiler_endpoint(directory, database, build):
    from parallel_process import run_parallel

    with tempfile.TemporaryDirectory(dir=build, prefix="batter-cargo-env-probe-") as scratch:
        probe = Path(scratch)
        (probe / "src").mkdir()
        (probe / "Cargo.toml").write_text(
            '[package]\nname = "cargo-env-probe"\nversion = "0.0.0"\nedition = "2021"\n[workspace]\n')
        (probe / "build.rs").write_text(BUILD_SCRIPT)
        (probe / "src/lib.rs").touch()
        (probe / "python").symlink_to(sys.executable)
        (probe / "observe.py").symlink_to(Path(__file__).resolve())
        salt = os.urandom(32)
        (probe / "salt").write_bytes(salt)
        expected = hashlib.sha256(salt + database.encode("utf-8")).hexdigest()
        command = ["cargo", "check", "--lib", "--quiet", "--offline",
                   "--config", cargo_build_config(probe / "target"), "--target-dir", str(probe / "target"),
                   "--manifest-path", str(probe / "Cargo.toml")]
        result, = run_parallel([command], cwd=directory, timeout=300, output_limit=64 * 1024)
        failure = "could not ask Cargo which [env] settings apply"
        if (probe / "wrapped").exists():
            raise ValueError("live SQLx preparation requires a wrapper-free Cargo compiler")
        if not result.ok:
            raise ValueError(failure)
        try:
            names, digest, has_offline_dir, compiler = json.loads((probe / "answer").read_bytes())
        except (OSError, ValueError):
            raise ValueError(failure) from None
        if (not isinstance(names, list)
                or any(not re.fullmatch(r"PG[A-Za-z0-9_]*", name) for name in names)
                or not isinstance(has_offline_dir, bool)
                or not isinstance(compiler, str)):
            raise ValueError(failure)
        return names, digest == expected, has_offline_dir, os.fsdecode(compiler.encode("utf-8"))


@contextmanager
def _guard_compiler(settings, packages, build):
    # Keep the active launcher and config outside CARGO_TARGET_DIR so a
    # `cargo clean` fallback inside `sqlx prepare` cannot delete them mid-run.
    guard_parent = Path(build).parent
    Path(build).mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=guard_parent, prefix="batter-prepare-compiler-") as scratch:
        root = Path(scratch)
        (root / "settings").write_text(json.dumps(settings), encoding="ascii")
        launcher = root / "rustc"
        # Both paths may contain spaces or non-ASCII bytes under C locales.
        # The command contains no credentials.
        command = [sys.executable, "-I", "-S", str(Path(__file__).resolve()), "guard", str(root)]
        launcher.write_bytes(os.fsencode('#!/bin/sh\nexec ' + shlex.join(command) + ' "$@"\n'))
        launcher.chmod(0o700)
        config = root / "compiler.toml"
        path = json.dumps(utf8_from_path(launcher), ensure_ascii=False)
        output = json.dumps(utf8_from_path(build), ensure_ascii=False)
        config.write_text(
            f'[build]\ntarget-dir = {output}\nbuild-dir = {output}\nrustc = {path}\nrustc-wrapper = ""\nrustc-workspace-wrapper = ""\n'
            f'[env]\nRUSTC = {{ value = {path}, force = true }}\n'
            'RUSTC_WRAPPER = { value = "", force = true }\n'
            'RUSTC_WORKSPACE_WRAPPER = { value = "", force = true }\n', encoding="utf-8")
        yield launcher, config
        if any(not (root / package).is_file() for package in packages):
            raise ValueError("Cargo did not run the checked compiler for every query package")


@contextmanager
def guard_preparation(compiler, database, packages, build, *, offline_dir=None):
    """Check the actual Cargo-provided environment immediately before exec of rustc."""
    salt = os.urandom(32)
    settings = {
        "mode": "prepare",
        "rustc": utf8_from_path(compiler),
        "packages": list(packages),
        "salt": salt.hex(),
        "digest": hashlib.sha256(salt + database.encode("utf-8")).hexdigest(),
        "offline_dir": utf8_from_path(Path(offline_dir).resolve()) if offline_dir is not None else None,
    }
    with _guard_compiler(settings, packages, build) as guarded:
        yield guarded


@contextmanager
def guard_offline_verification(compiler, packages, build):
    """Check that offline verification sees SQLX_OFFLINE=true and no DATABASE_URL or SQLX_OFFLINE_DIR."""
    settings = {
        "mode": "offline",
        "rustc": utf8_from_path(compiler),
        "packages": list(packages),
    }
    with _guard_compiler(settings, packages, build) as guarded:
        yield guarded


def compile_checked(root, args):
    settings = json.loads((root / "settings").read_bytes())
    mode = settings["mode"]
    if mode == "prepare":
        names, digest, _ = endpoint_signature(bytes.fromhex(settings["salt"]))
        if names or digest != settings["digest"]:
            sys.exit("refusing a compiler endpoint different from the PostgreSQL settings checked by psql")
        if is_truthy_sqlx_bool(os.environb.get(b"SQLX_OFFLINE")):
            sys.exit("refusing live SQLx preparation with SQLX_OFFLINE enabled")
        actual_dir = os.environb.get(b"SQLX_OFFLINE_DIR")
        expected_dir = settings["offline_dir"]
        if expected_dir is None:
            if actual_dir is not None:
                sys.exit("refusing a compiler SQLX_OFFLINE_DIR during preparation")
        elif actual_dir is None or Path(os.fsdecode(actual_dir)).resolve() != path_from_utf8(expected_dir).resolve():
            sys.exit("refusing a compiler SQLX_OFFLINE_DIR outside the temporary preparation directory")
    elif mode == "offline":
        if not is_truthy_sqlx_bool(os.environb.get(b"SQLX_OFFLINE")):
            sys.exit("refusing offline verification without SQLX_OFFLINE enabled")
        if os.environb.get(b"DATABASE_URL"):
            sys.exit("refusing offline verification with DATABASE_URL set")
        if b"SQLX_OFFLINE_DIR" in os.environb:
            sys.exit("refusing offline verification with SQLX_OFFLINE_DIR overriding package .sqlx caches")
    else:
        sys.exit("unknown compiler guard mode")
    package = os.environ.get("CARGO_PKG_NAME")
    if package in settings["packages"] and "--crate-name" in args:
        name = args[args.index("--crate-name") + 1]
        library = any(a == "--crate-type" and b in ("lib", "rlib") for a, b in zip(args, args[1:]))
        metadata = any(a.startswith("--emit=") and "metadata" in a[7:].split(",") for a in args)
        if name == package.replace("-", "_") and library and metadata:
            (root / package).touch()
    rustc = os.fsdecode(settings["rustc"].encode("utf-8"))
    os.execv(rustc, [rustc, *args])


if __name__ == "__main__":
    if sys.argv[1] == "observe":
        observe()
    elif sys.argv[1] == "guard":
        compile_checked(Path(sys.argv[2]), sys.argv[3:])
