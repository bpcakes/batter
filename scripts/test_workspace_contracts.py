"""Failure controls for the workspace contract gate."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from check_workspace_contracts import (
    READERS, ROOT, history_errors, manifest_errors, toolchain_channel, verify_adopted_bundle,
)


class WorkspaceContractTests(unittest.TestCase):
    def test_migration_reader_and_cli_keep_separate_dependency_trees(self):
        for package, excluded in [
            ("batter-migrations", {"anyhow", "tar", "tempfile", "tokio"}),
            ("batter-cli", {"batter-core", "tokio", "tokio-util", "tracing"}),
        ]:
            with self.subTest(package=package):
                tree = subprocess.check_output([
                    "cargo", "tree", "--locked", "-p", package, "--edges", "normal,build",
                    "--prefix", "none", "--format", "{p}",
                ], cwd=ROOT, text=True)
                packages = {line.split()[0] for line in tree.splitlines() if line.strip()}
                self.assertIn("batter-migrations", packages)
                self.assertEqual(packages & excluded, set())

    def test_feature_target_and_build_edges_cannot_invert_ownership(self):
        def dependency(name, kind=None, optional=False):
            return dict(name=name, kind=kind, optional=optional, rename="alias", target="cfg(unix)")

        def errors(name, *deps, version="1.2.3"):
            area = "examples" if name.startswith("batter-example") else "crates"
            package = dict(name=name, dependencies=deps, rust_version=version,
                           manifest_path=ROOT / area / name / "Cargo.toml")
            return manifest_errors([package], "1.2.3")

        for name, dep in [
            ("batter-axum", dependency("batter", "build", True)),
            ("batter-core", dependency("runlimit-core", optional=True)),
            ("batter-at-rest", dependency("batter-sqlx")),
            ("batter-at-rest", dependency("runlimit-core")),
            ("batter-test-support", dependency("batter-sqlx")),
            ("batter-migrations", dependency("batter-core")),
            ("batter-migrations", dependency("runledger-core", "build", True)),
            ("batter-cli", dependency("batter-core")),
            ("batter-cli", dependency("batter")),
            ("batter-cli", dependency("batter-sqlx")),
            ("batter-outbound-http", dependency("batter-core")),
            ("runlimit-postgres", dependency("batter-sqlx")),
        ]:
            with self.subTest(name=name):
                self.assertTrue(errors(name, dep))
        self.assertFalse(errors("batter-example-reference-service", dependency("batter")))
        self.assertFalse(errors("batter-outbound-http", dependency("batter-core", optional=True)))
        self.assertFalse(errors("batter-at-rest", dependency("batter-core")))
        self.assertFalse(errors("runlimit-core", dependency("batter-core")))
        self.assertFalse(errors("batter-core", dependency("batter-test-support", "dev")))
        self.assertFalse(errors("batter-migrations", dependency("batter", "dev")))
        self.assertFalse(errors("batter-cli", dependency("batter-migrations")))
        self.assertFalse(errors("batter-cli", dependency("batter-core", "dev")))
        self.assertTrue(errors("batter", version="1.2.2"))

    def test_rewritten_mirrors_renames_and_digest_substitution_fail(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)

            def git(*args):
                subprocess.run(["git", *args], cwd=repo, check=True, capture_output=True)

            def put(name, data):
                path = repo / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(data)
                return path

            git("init", "-q")
            names = ["runledger/migrations/1.sql", "runledger/pkg/migrations/1.sql",
                     "runlimit/pkg/attempts-migrations/1.sql"]
            for name in names:
                put(name, "original")
            inventory = "runlimit/upstream-assets.json"
            put(inventory, json.dumps({"old.sql": "original-digest"}))
            git("add", ".")
            git("-c", "user.name=Test", "-c", "user.email=test@localhost",
                "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", "commit", "-qm", "base")
            put("runledger/migrations/2.sql", "forward")
            put(inventory, json.dumps({"provenance/old.sql": "original-digest"}))
            git("add", ".")
            self.assertEqual(history_errors(repo, "HEAD"), [])
            for name in names[:2]:
                put(name, "matching rewritten copies")
            (repo / names[2]).rename(repo / names[2].replace("1.sql", "2.sql"))
            put(inventory, json.dumps({"old.sql": "different-digest"}))
            errors = history_errors(repo, "HEAD")
            self.assertEqual({line.split(":")[0] for line in errors}, {*names, inventory})

    def test_declared_readers_require_a_workspace_build_target_and_dependency(self):
        reader = Path("examples/app")
        package = dict(name="app", rust_version="1.2.3", manifest_path=ROOT / reader / "Cargo.toml",
                       dependencies=[], targets=[{"kind": ["custom-build"]}])
        self.assertTrue(manifest_errors([], "1.2.3", {reader}))
        self.assertTrue(manifest_errors([package], "1.2.3", {reader}))
        package["dependencies"] = [dict(name="batter-migrations", kind="build", rename="reader")]
        self.assertFalse(manifest_errors([package], "1.2.3", {reader}))
        package["targets"] = []
        self.assertTrue(manifest_errors([package], "1.2.3", {reader}))

    def test_registry_is_explicit_per_bundle_and_revision(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)

            def git(*args):
                return subprocess.check_output([
                    "git", "-c", "user.name=Test", "-c", "user.email=test@localhost",
                    "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", *args,
                ], cwd=repo).decode().strip()

            def put(name, data):
                path = repo / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(data)
                return path

            def commit():
                git("add", ".")
                git("commit", "-qm", "test")
                return git("rev-parse", "HEAD")

            calls = []

            def verify(root, bundle, base, at):
                calls.append((bundle.as_posix(), base, at))

            git("init", "-q")
            bundles = ["runledger/migrations", "examples/app/migrations", "shared/db"]
            for bundle in bundles:
                put(f"{bundle}/1_init.sql", "SELECT 1;")
            fixture = "crates/demo-migrations/tests/fixtures/mixed"
            put(f"{fixture}/1_init.sql", "unrelated")
            put(f"{fixture}/history.json", "{}")
            put(f"{fixture}/history/frozen.tar.zst", "frozen")
            plain = commit()
            readers = {bundle: ["examples/app"] for bundle in bundles}
            registry = put(READERS, json.dumps(readers))
            for bundle in bundles:
                put(f"{bundle}/history.json", json.dumps({"format": 1, "packs": []}))
            self.assertEqual(history_errors(repo, plain, verify), [])
            base = commit()
            put(f"{fixture}/1_init.sql", "modified")
            put(f"{fixture}/history.json", "altered")
            put(f"{fixture}/history/frozen.tar.zst", "edited")
            put("examples/app/migrations/2_next.sql", "forward")
            git("add", ".")
            self.assertEqual(history_errors(repo, base, verify), [])
            self.assertEqual(calls, [])

            for bundle in bundles:
                (repo / bundle / "1_init.sql").unlink()
                put(f"{bundle}/history.json", "new inventory")
                put(f"{bundle}/history/pack.tar.zst", "pack")
            self.assertEqual(history_errors(repo, base, verify), [])
            self.assertEqual(calls, [(name, base, None) for name in sorted(bundles)])
            calls.clear()
            at = commit()
            self.assertTrue(history_errors(repo, plain, verify, at=at), "adopt before packing")
            self.assertEqual(calls, [])
            registry.unlink()
            self.assertTrue(history_errors(repo, base, verify))
            self.assertEqual(calls, [])
            self.assertEqual(history_errors(repo, base, verify, at=at), [])
            self.assertEqual(calls, [(name, base, at) for name in sorted(bundles)])
            git("checkout", "--", str(READERS))

            calls.clear()
            put("runledger/migrations/history/nested/stray", "extra")
            self.assertEqual(history_errors(repo, at, verify), [])
            self.assertEqual(calls, [("runledger/migrations", at, None)])
            calls.clear()
            put("runlimit/attempts-migrations/history/stray", "extra")
            git("add", ".")
            self.assertIn("runlimit/attempts-migrations/history/stray", history_errors(repo, at, verify)[0])
            self.assertEqual(calls, [("runledger/migrations", at, None)])
            (repo / "runledger/migrations/history.json").unlink()
            self.assertTrue(any("requires a regular history.json" in line
                                for line in history_errors(repo, at, verify)))

    def test_bundle_verifier_keeps_the_pinned_toolchain_outside_this_checkout(self):
        pinned = toolchain_channel(ROOT / "rust-toolchain.toml")
        done = subprocess.CompletedProcess([], 0, "", "")
        for inherited, expected in [(None, pinned), ("nightly", "nightly")]:
            with self.subTest(inherited=inherited), tempfile.TemporaryDirectory() as tmp, \
                    patch.dict(os.environ), \
                    patch("check_workspace_contracts.subprocess.run", return_value=done) as run:
                os.environ.pop("RUSTUP_TOOLCHAIN", None)
                if inherited:
                    os.environ["RUSTUP_TOOLCHAIN"] = inherited
                self.assertIsNone(verify_adopted_bundle(Path(tmp), Path("migrations"), "HEAD"))
                self.assertEqual(run.call_args.kwargs["cwd"], Path(tmp))
                self.assertEqual(run.call_args.kwargs["env"]["RUSTUP_TOOLCHAIN"], expected)

    def test_real_cli_verifier_enforces_committed_bytes_and_reader_adoption(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)

            def git(*args):
                return subprocess.run(
                    [
                        "git",
                        "-c", "user.name=Test",
                        "-c", "user.email=test@localhost",
                        "-c", "commit.gpgsign=false",
                        "-c", "core.autocrlf=false",
                        "-c", "core.hooksPath=/dev/null",
                        *args,
                    ],
                    cwd=repo,
                    check=True,
                    capture_output=True,
                )

            build = subprocess.run(
                [
                    "cargo", "build", "--quiet", "--locked",
                    "--manifest-path", str(ROOT / "Cargo.toml"),
                    "-p", "batter-cli", "--bin", "batter",
                    "--message-format=json",
                ],
                cwd=ROOT,
                check=True,
                capture_output=True,
                text=True,
            )
            batter_bin = None
            for line in build.stdout.splitlines():
                message = json.loads(line)
                if (
                    message.get("reason") == "compiler-artifact"
                    and message.get("target", {}).get("name") == "batter"
                    and message.get("executable")
                ):
                    batter_bin = message["executable"]
            self.assertIsNotNone(batter_bin)

            def batter(*args):
                subprocess.run(
                    [batter_bin, "migrations", *args],
                    cwd=repo,
                    check=True,
                    capture_output=True,
                    text=True,
                )

            def put_bytes(name, data):
                path = repo / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(data)
                return path

            def commit(message):
                git("add", ".")
                git("commit", "-qm", message)
                return git("rev-parse", "HEAD").stdout.decode().strip()

            git("init", "-q")
            put_bytes(
                "examples/app/Cargo.toml",
                b'[package]\nname = "app"\nversion = "0.1.0"\n\n[build-dependencies]\nbatter-migrations.workspace = true\n',
            )
            put_bytes(
                "examples/app/build.rs",
                b'fn main() { batter_migrations::Embedder::new(env!("CARGO_MANIFEST_DIR"), "out").unwrap().embed("migrations", "app").unwrap(); }\n',
            )
            put_bytes("examples/app/src/lib.rs", b'pub static M: () = include!(concat!(env!("OUT_DIR"), "/app.rs"));\n')
            put_bytes("examples/app/migrations/1_init.sql", b"SELECT 1;\r\n")
            put_bytes("examples/direct/Cargo.toml", b'[package]\nname = "direct"\nversion = "0.1.0"\n')
            put_bytes("examples/direct/src/lib.rs", b'pub static M: () = sqlx::migrate!("./migrations");\n')
            put_bytes("examples/direct/migrations/1_init.sql", b"SELECT 1;\n")
            commit("published")
            git("tag", "published")

            put_bytes("examples/app/migrations/2_late.sql", b"SELECT 2;\r\n")
            batter("init", "--dir", "examples/app/migrations")
            batter("init", "--dir", "examples/direct/migrations")
            put_bytes(READERS, json.dumps({"examples/app/migrations": ["examples/app"]}).encode())
            adopted_base = commit("adopt")

            put_bytes("examples/app/migrations/history/stray", b"unexpected")
            self.assertIn("unexpected history entry", history_errors(repo, adopted_base)[0])
            bad = commit("stray")
            self.assertIn("unexpected history entry", history_errors(repo, adopted_base, at=bad)[0])
            git("checkout", "-q", adopted_base)

            batter("pack", "--dir", "examples/app/migrations", "--revision", "published")
            self.assertEqual(history_errors(repo, adopted_base), [])
            packed = commit("pack app")
            self.assertEqual(history_errors(repo, adopted_base, at="HEAD"), [])

            put_bytes("examples/app/migrations/2_late.sql", b"SELECT 99;\r\n")
            local_errors = history_errors(repo, packed)
            self.assertEqual(len(local_errors), 1)
            self.assertIn("examples/app/migrations:", local_errors[0])
            self.assertEqual(history_errors(repo, adopted_base, at="HEAD"), [])
            git("checkout", "--", "examples/app/migrations/2_late.sql")

            put_bytes(".gitattributes", b"examples/app/migrations/2_late.sql text eol=crlf\n")
            git("add", ".gitattributes")
            git("add", "--renormalize", "examples/app/migrations/2_late.sql")
            git("commit", "-qm", "renormalize crlf")
            self.assertEqual((repo / "examples/app/migrations/2_late.sql").read_bytes(), b"SELECT 2;\r\n")
            self.assertEqual(git("show", "HEAD:examples/app/migrations/2_late.sql").stdout, b"SELECT 2;\n")
            self.assertEqual(history_errors(repo, packed), [])
            committed_errors = history_errors(repo, packed, at="HEAD")
            self.assertEqual(len(committed_errors), 1)
            self.assertIn("2_late.sql changed", committed_errors[0])

            git("checkout", "-q", adopted_base)
            batter("pack", "--dir", "examples/direct/migrations", "--revision", "published")
            commit("pack direct reader")
            direct_errors = history_errors(repo, adopted_base, at="HEAD")
            self.assertIn(
                "examples/direct/migrations/1_init.sql: published migration changed; add a forward migration",
                direct_errors,
            )
