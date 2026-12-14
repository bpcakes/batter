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
            put(
                "examples/app/Cargo.toml",
                '[package]\nname = "app"\nversion = "0.1.0"\n\n[build-dependencies]\nbatter-migrations.workspace = true\n',
            )
            put(
                "examples/app/build.rs",
                'fn main() { batter_migrations::embed("migrations", "app", "out").unwrap(); }\n',
            )
            put("examples/app/src/lib.rs", 'pub static M: () = include!(concat!(env!("OUT_DIR"), "/app.rs"));\n')
            put("examples/app/migrations/1_init.sql", "SELECT 1;\n")
            put("examples/app/migrations/history.json", json.dumps({"format": 1, "packs": []}) + "\n")
            pack_name = "examples/app/migrations/history/" + "a" * 64 + ".tar.zst"
            put(pack_name, "pack-bytes")
            put("examples/direct/Cargo.toml", '[package]\nname = "direct"\nversion = "0.1.0"\n')
            put("examples/direct/src/lib.rs", 'pub static M: () = sqlx::migrate!("./migrations");\n')
            put("examples/direct/migrations/1_init.sql", "SELECT 1;\n")
            put("examples/direct/migrations/history.json", json.dumps({"format": 1, "packs": []}) + "\n")
            generated = 'include!(concat!(env!("OUT_DIR"), "/{name}.rs"))'
            incomplete = {
                "hybrid": 'sqlx::migrate!("./migrations")',
                "raw": 'sqlx::migrate!(r"./migrations")',
                "hashed": 'sqlx::migrate!(r#"migrations"#)',
                "bracketed": 'sqlx::migrate!["./migrations"]',
                "both": f'({generated}, sqlx::migrate! {{ r"migrations" }})',
                # A quote character literal must not shift later strings into comment-hiding code.
                "charquote": f"({generated}, '\"', \"src/*.sql\", sqlx::migrate!(\"./migrations\"))",
                "bytequote": f"({generated}, b'\"', \"https://x\", sqlx::migrate!(\"./migrations\"))",
                "escapedquote": f"({generated}, '\\\"', \"src/*.sql\", sqlx::migrate!(\"./migrations\"))",
                "unused": "()",
            }
            readers = {
                "rawreader": generated,
                "quotereader": f"(None::<&'static str>, '\"', {generated}) /* sqlx::migrate!(\"./migrations\") */",
            }
            for name, expression in {**incomplete, **readers}.items():
                path = 'r#"./migrations"#' if name == "rawreader" else '"migrations"'
                put(
                    f"examples/{name}/Cargo.toml",
                    f'[package]\nname = "{name}"\nversion = "0.1.0"\n\n'
                    "[build-dependencies]\nbatter-migrations.workspace = true\n",
                )
                put(
                    f"examples/{name}/build.rs",
                    f'fn main() {{ batter_migrations::embed({path}, "{name}", "out").unwrap(); }}\n',
                )
                put(f"examples/{name}/src/lib.rs", f"pub static M: _ = {expression.replace('{name}', name)};\n")
                put(f"examples/{name}/migrations/1_init.sql", "SELECT 1;\n")
                put(f"examples/{name}/migrations/history.json", json.dumps({"format": 1, "packs": []}) + "\n")
            fixture = "crates/demo-migrations/tests/fixtures/mixed"
            put(f"{fixture}/1_init.sql", "SELECT 1;\n")
            put(f"{fixture}/history.json", json.dumps({"format": 1, "packs": []}) + "\n")
            put(f"{fixture}/history/{'b' * 64}.tar.zst", "pack-bytes")
            git("add", ".")
            git("-c", "user.name=Test", "-c", "user.email=test@localhost",
                "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", "commit", "-qm", "base")

            calls = []

            def accept(root, bundle, base, at):
                calls.append((bundle.as_posix(), base, at))
                return None

            put("examples/app/migrations/2_next.sql", "SELECT 2;\n")
            self.assertEqual(history_errors(repo, "HEAD", verify_adopted=accept), [])
            self.assertEqual(calls, [])

            (repo / "examples/app/migrations/1_init.sql").unlink()
            put("examples/app/migrations/history.json", json.dumps({"format": 1, "packs": [{"files": 1}]}) + "\n")
            self.assertEqual(history_errors(repo, "HEAD", verify_adopted=accept), [])
            self.assertEqual(calls, [("examples/app/migrations", "HEAD", None)])

            calls.clear()
            errors = history_errors(
                repo,
                "HEAD",
                verify_adopted=lambda root, bundle, base, at: f"{bundle.as_posix()}: mismatch",
            )
            self.assertEqual(errors, ["examples/app/migrations: mismatch"])

            calls.clear()
            put("examples/app/src/lib.rs", 'pub static M: () = sqlx::migrate!("./migrations");\n')
            errors = history_errors(repo, "HEAD", verify_adopted=accept)
            self.assertEqual(calls, [])
            self.assertIn("examples/app/migrations/1_init.sql: published migration changed; add a forward migration", errors)

            calls.clear()
            git("checkout", "--", "examples/app")
            put(pack_name, "tampered")
            self.assertEqual(history_errors(repo, "HEAD", verify_adopted=accept), [])
            self.assertEqual(calls, [("examples/app/migrations", "HEAD", None)])

            calls.clear()
            git("checkout", "--", "examples/app")
            (repo / "examples/app/migrations/history.json").unlink()
            self.assertEqual(history_errors(repo, "HEAD", verify_adopted=accept), [])
            self.assertEqual(calls, [("examples/app/migrations", "HEAD", None)])

            calls.clear()
            git("checkout", "--", "examples/app")
            (repo / "examples/direct/migrations/1_init.sql").unlink()
            errors = history_errors(repo, "HEAD", verify_adopted=accept)
            self.assertEqual(calls, [])
            self.assertEqual(
                errors,
                ["examples/direct/migrations/1_init.sql: published migration changed; add a forward migration"],
            )

            git("checkout", "--", "examples/direct")
            for name in incomplete:
                with self.subTest(reader=name):
                    calls.clear()
                    (repo / f"examples/{name}/migrations/1_init.sql").unlink()
                    errors = history_errors(repo, "HEAD", verify_adopted=accept)
                    self.assertEqual(calls, [])
                    self.assertEqual(
                        errors,
                        [f"examples/{name}/migrations/1_init.sql: published migration changed; add a forward migration"],
                    )
                    git("checkout", "--", f"examples/{name}")

            for name in readers:
                with self.subTest(reader=name):
                    calls.clear()
                    (repo / f"examples/{name}/migrations/1_init.sql").unlink()
                    self.assertEqual(history_errors(repo, "HEAD", verify_adopted=accept), [])
                    self.assertEqual(calls, [(f"examples/{name}/migrations", "HEAD", None)])
                    git("checkout", "--", f"examples/{name}")

            # A crate named *-migrations is not the bundle of test fixtures nested inside it.
            calls.clear()
            put(f"{fixture}/1_init.sql", "SELECT 2;\n")
            put(f"{fixture}/history.json", json.dumps({"format": 1, "packs": [{"files": 1}]}) + "\n")
            put(f"{fixture}/history/{'b' * 64}.tar.zst", "tampered")
            self.assertEqual(history_errors(repo, "HEAD", verify_adopted=accept), [])
            self.assertEqual(calls, [])
            git("checkout", "--", "crates/demo-migrations")

            calls.clear()
            git("checkout", "--", "examples/rawreader")
            (repo / "runledger/migrations/1_init.sql").unlink()
            put("runledger/migrations/history.json", json.dumps({"format": 1, "packs": []}) + "\n")
            errors = history_errors(repo, "HEAD", verify_adopted=accept)
            self.assertEqual(calls, [])
            self.assertEqual(
                errors,
                ["runledger/migrations/1_init.sql: published migration changed; add a forward migration"],
            )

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
                b'fn main() { batter_migrations::embed("migrations", "app", "out").unwrap(); }\n',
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
            adopted_base = commit("adopt")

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
