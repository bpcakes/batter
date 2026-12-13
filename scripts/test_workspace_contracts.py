"""Failure controls for the workspace contract gate."""
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

from check_workspace_contracts import ROOT, history_errors, manifest_errors


class WorkspaceContractTests(unittest.TestCase):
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

    def test_adopted_bundles_delegate_history_changes_to_catalog_verifier(self):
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
            put("runledger/migrations/1_init.sql", "SELECT 1;\n")
            put("examples/app/migrations/1_init.sql", "SELECT 1;\n")
            put("examples/app/migrations/history.json", json.dumps({"format": 1, "packs": []}) + "\n")
            pack_name = "examples/app/migrations/history/" + "a" * 64 + ".tar.zst"
            put(pack_name, "pack-bytes")
            git("add", ".")
            git("-c", "user.name=Test", "-c", "user.email=test@localhost",
                "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", "commit", "-qm", "base")

            calls = []

            def accept(root, bundle, base):
                calls.append((bundle.as_posix(), base))
                return None

            put("examples/app/migrations/2_next.sql", "SELECT 2;\n")
            self.assertEqual(history_errors(repo, "HEAD", verify_adopted=accept), [])
            self.assertEqual(calls, [])

            (repo / "examples/app/migrations/1_init.sql").unlink()
            put("examples/app/migrations/history.json", json.dumps({"format": 1, "packs": [{"files": 1}]}) + "\n")
            self.assertEqual(history_errors(repo, "HEAD", verify_adopted=accept), [])
            self.assertEqual(calls, [("examples/app/migrations", "HEAD")])

            calls.clear()
            errors = history_errors(
                repo,
                "HEAD",
                verify_adopted=lambda root, bundle, base: f"{bundle.as_posix()}: mismatch",
            )
            self.assertEqual(errors, ["examples/app/migrations: mismatch"])

            git("checkout", "--", "examples/app/migrations")
            put(pack_name, "tampered")
            self.assertEqual(history_errors(repo, "HEAD", verify_adopted=accept), [])
            self.assertEqual(calls, [("examples/app/migrations", "HEAD")])

            calls.clear()
            git("checkout", "--", "examples/app/migrations")
            (repo / "examples/app/migrations/history.json").unlink()
            self.assertEqual(history_errors(repo, "HEAD", verify_adopted=accept), [])
            self.assertEqual(calls, [("examples/app/migrations", "HEAD")])

            calls.clear()
            git("checkout", "--", "examples/app/migrations")
            (repo / "runledger/migrations/1_init.sql").unlink()
            put("runledger/migrations/history.json", json.dumps({"format": 1, "packs": []}) + "\n")
            errors = history_errors(
                repo,
                "HEAD",
                verify_adopted=lambda root, bundle, base: f"{bundle.as_posix()}: missing 1_init.sql",
            )
            self.assertEqual(errors, ["runledger/migrations: missing 1_init.sql"])
