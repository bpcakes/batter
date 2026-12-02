"""Exercise facade rejection diagnostics after warming the real Cargo cache."""

from contextlib import redirect_stderr, redirect_stdout
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

import check_facade_features as facade


class CachedConsumerTests(unittest.TestCase):
    def test_external_commands_force_offline_sqlx_without_changing_parent(self):
        inherited = {"SQLX_OFFLINE": "false", "DATABASE_URL": "ambient-endpoint-marker"}
        probe = ("import json, os; print(json.dumps([os.environ['SQLX_OFFLINE'], "
                 "os.environ['DATABASE_URL']]))")
        with tempfile.TemporaryDirectory(prefix="facade-environment-control-") as directory, \
                patch.dict(os.environ, inherited):
            observed = facade.execute([sys.executable, "-c", probe], Path(directory))
            self.assertEqual(json.loads(observed), ["true", inherited["DATABASE_URL"]])
            self.assertEqual(os.environ["SQLX_OFFLINE"], "false")
            self.assertEqual(os.environ["DATABASE_URL"], inherited["DATABASE_URL"])

    def test_negative_launches_force_offline_sqlx_without_changing_parent(self):
        inherited = {"SQLX_OFFLINE": "false", "DATABASE_URL": "ambient-endpoint-marker"}
        # Replace Cargo's output, not the runner: every launch is a real child.
        probe = """
import json, os, pathlib, sys
with pathlib.Path('environments.jsonl').open('a') as output:
    output.write(json.dumps([os.environ['SQLX_OFFLINE'], os.environ['DATABASE_URL']]) + '\\n')
if sys.argv[1] == 'test':
    print('test result: ok. 9 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;')
    sys.exit(0)
source = pathlib.Path('src/main.rs').read_text()
if 'interruptions' in source:
    print('error[E0451]: fields `report` and `interruptions` are private', file=sys.stderr)
elif 'fn forge(' in source:
    print('error[E0451]: field `report` is private', file=sys.stderr)
elif 'fn fabricate(' in source:
    print('error[E0639]: cannot create non-exhaustive struct `ShutdownReport`', file=sys.stderr)
elif 'fn classify_owned(' in source:
    print('error[E0599]: no method named `into_outcome` found for struct `ShutdownReport`', file=sys.stderr)
elif 'fn discard(' in source:
    print('unused_must_use: SharedShutdownReport', file=sys.stderr)
else:
    print('error[E0432]: unresolved import batter::runledger::native::test_support', file=sys.stderr)
sys.exit(101)
"""
        root_lock = (facade.ROOT / "Cargo.lock").read_bytes()
        for kind, count in (("feature", 1), ("checked-completion", 7)):
            with self.subTest(kind=kind), \
                    tempfile.TemporaryDirectory(prefix="facade-negative-environment-") as directory, \
                    patch.dict(os.environ, inherited), \
                    patch.object(facade, "run_metadata", return_value={}), \
                    patch.object(facade, "check_graph"), \
                    patch.object(facade, "normal_names", return_value=set()):
                parent = Path(directory)
                cargo = [sys.executable, "-c", probe]
                if kind == "feature":
                    facade.run_negative_case(cargo, "host", root_lock, parent, parent / "target",
                                             ("runledger",), "runledger-test-support",
                                             "batter::runledger::native::test_support")
                else:
                    with redirect_stdout(io.StringIO()):
                        facade.run_checked_completion_case(cargo, "host", root_lock, set(),
                                                           parent, parent / "target")
                captures = list(parent.glob("*/environments.jsonl"))
                self.assertEqual(len(captures), 1)
                observed = [json.loads(line) for line in captures[0].read_text().splitlines()]
                self.assertEqual(observed, [["true", inherited["DATABASE_URL"]]] * count)
                self.assertEqual(os.environ["SQLX_OFFLINE"], "false")
                self.assertEqual(os.environ["DATABASE_URL"], inherited["DATABASE_URL"])

    def test_warm_cache_preserves_disabled_imports_and_rejects_false_negatives(self):
        toolchain = os.environ.get("RUSTUP_TOOLCHAIN") or facade.execute(
            ["rustup", "show", "active-toolchain"], facade.ROOT).split()[0]
        cargo = ["cargo", "+" + toolchain]
        rustc = facade.execute(["rustc", "+" + toolchain, "-vV"], facade.ROOT)
        host = next(line.split(": ", 1)[1] for line in rustc.splitlines()
                    if line.startswith("host: "))
        baseline = json.loads(facade.execute(
            cargo + ["metadata", "--format-version", "1", "--filter-platform", host,
                     "--all-features", "--locked"], facade.ROOT))
        target = facade.consumer_target(baseline, rustc)
        root_lock = (facade.ROOT / "Cargo.lock").read_bytes()
        with tempfile.TemporaryDirectory(prefix="facade-cache-control-") as directory:
            parent = Path(directory)
            facade.run_positive_case(cargo, host, root_lock, facade.source_tuples(baseline),
                                     parent, target, ("at-rest",))
            facade.run_negative_case(cargo, host, root_lock, parent, target,
                                     (), "at-rest", "batter::at_rest")
            # An enabled import must invalidate a purported rejection, even
            # after a different consumer with the same package name failed.
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()), \
                    self.assertRaisesRegex(RuntimeError, "did not fail at the intended API"):
                facade.run_negative_case(cargo, host, root_lock, parent, target,
                                         (), "enabled-control", "batter::operation::OperationContext")
            # Nor may that successful consumer mask the next disabled import.
            facade.run_negative_case(cargo, host, root_lock, parent, target,
                                     (), "disabled-control", "batter::at_rest")
        self.assertTrue(target.is_dir())
        self.assertEqual((facade.ROOT / "Cargo.lock").read_bytes(), root_lock)


class ShippedOutboundSelectionTests(unittest.TestCase):
    TREE = "\n".join([
        "batter v0.0.1 (/workspace/crates/batter)|outbound-http",
        "reqwest v0.13.5|__rustls,__tls,rustls-no-provider",
        "reqwest v0.12.28|__rustls,rustls-tls-webpki-roots",
        "reqwest v0.13.5|__rustls,__tls,rustls-no-provider (*)",
        "reqwest-middleware v0.4.2|",
    ])
    SHIPPED = "hyper v1.11.1|client,http1\nhyper-util v0.1.20|tokio"

    def test_tree_features_map_each_version_and_ignore_other_packages(self):
        self.assertEqual(facade.tree_features(self.TREE, "reqwest"), {
            "reqwest v0.13.5": frozenset({"__rustls", "__tls", "rustls-no-provider"}),
            "reqwest v0.12.28": frozenset({"__rustls", "rustls-tls-webpki-roots"}),
        })

    def test_tree_features_reject_two_selections_of_one_version(self):
        with self.assertRaisesRegex(RuntimeError, "more than one feature set"):
            facade.tree_features("reqwest v0.13.5|__tls\nreqwest v0.13.5|__tls,gzip", "reqwest")

    def test_the_tree_command_keeps_the_batch_selection_without_its_example(self):
        command = facade.shipped_example_tree_command(["cargo", "+toolchain"])
        selection = [part for part in facade.OUTBOUND_SHIPPED_EXAMPLE[2:]
                     if part not in ("--example", "outbound_exchange")]
        self.assertEqual(command[:3], ["cargo", "+toolchain", "tree"])
        self.assertEqual(command[3:3 + len(selection)], selection)
        self.assertNotIn("--example", command)
        self.assertEqual(command[command.index("-e") + 1], "normal,dev")

    def test_a_pooled_transport_in_either_graph_is_rejected(self):
        for graph in (0, 1):
            for forbidden in ("reqwest v0.13.5|rustls-no-provider",
                              "hyper-util v0.1.20|client-legacy,tokio"):
                outputs = [self.SHIPPED, self.SHIPPED]
                outputs[graph] = (self.SHIPPED + "\n" + forbidden if forbidden.startswith("reqwest")
                                  else self.SHIPPED.replace("hyper-util v0.1.20|tokio", forbidden))
                with self.subTest(graph=graph, forbidden=forbidden), \
                        patch.object(facade, "execute", side_effect=outputs), \
                        self.assertRaisesRegex(RuntimeError, "must (not depend|use)"):
                    facade.check_shipped_outbound_selection(["cargo"])

    def test_the_real_example_build_matches_and_the_package_test_build_does_not(self):
        toolchain = os.environ.get("RUSTUP_TOOLCHAIN") or facade.execute(
            ["rustup", "show", "active-toolchain"], facade.ROOT).split()[0]
        cargo = ["cargo", "+" + toolchain]
        # main() resolves the graph online before this offline check; do the
        # same, so the test does not rely on an earlier test filling the cache.
        host = facade.execute(["rustc", "+" + toolchain, "--print", "host-tuple"], facade.ROOT).strip()
        facade.execute(cargo + ["metadata", "--format-version", "1", "--filter-platform", host,
                                "--all-features", "--locked"], facade.ROOT)
        self.assertIn("owned HTTP/1", facade.check_shipped_outbound_selection(cargo))
        # Control: batter-outbound-http's own test build compiles the dev-only
        # features, so the comparison distinguishes the two real graphs.
        own = facade.tree_features(facade.execute(
            cargo + ["tree", "-p", "batter-outbound-http", "-e", "normal,dev", "--locked"]
            + facade.TREE_FEATURES, facade.ROOT), "reqwest")
        self.assertEqual(len(own), 1)
        self.assertLessEqual({"gzip", "http2"}, set(next(iter(own.values()))))


class SqlxOfflineTests(unittest.TestCase):
    @staticmethod
    def metadata(*dependencies):
        return {"workspace_members": ["adapter"],
                "packages": [{"id": "adapter", "name": "batter-sqlx", "dependencies": list(dependencies)}]}

    SQLX = {"name": "sqlx", "kind": None, "features": ["runtime-tokio", "postgres", "macros"],
            "uses_default_features": False}

    @staticmethod
    def shape(name, features=("offline",), defaults=False):
        return {"name": name, "kind": None, "features": list(features), "uses_default_features": defaults}

    def test_sqlx_macros_with_or_without_the_shape_edges_passes(self):
        dev_core = {"name": "sqlx-core", "kind": "dev", "features": ["json"], "uses_default_features": True}
        facade.declared_sqlx_offline(self.metadata(self.SQLX, dev_core))
        facade.declared_sqlx_offline(
            self.metadata(self.SQLX, self.shape("sqlx-core"), self.shape("sqlx-postgres")))

    def test_a_shape_edge_beyond_offline_is_rejected(self):
        for edge in (self.shape("sqlx-core", ("offline", "json")),
                     self.shape("sqlx-postgres", defaults=True)):
            with self.subTest(edge=edge), self.assertRaisesRegex(RuntimeError, edge["name"]):
                facade.declared_sqlx_offline(self.metadata(self.SQLX, edge))

    def test_another_internal_sqlx_dependency_is_rejected(self):
        for name in ("sqlx-sqlite", "sqlx-mysql", "sqlx-macros-core"):
            with self.subTest(name=name), self.assertRaisesRegex(RuntimeError, name):
                facade.declared_sqlx_offline(self.metadata(self.SQLX, self.shape(name)))

    def test_sqlx_without_macros_is_rejected_even_with_the_shape_edges(self):
        plain = dict(self.SQLX, features=["runtime-tokio", "postgres"])
        with self.assertRaisesRegex(RuntimeError, "macros feature"):
            facade.declared_sqlx_offline(
                self.metadata(plain, self.shape("sqlx-core"), self.shape("sqlx-postgres")))

    def test_the_workspace_manifest_coordinates_offline_through_macros(self):
        metadata = json.loads(facade.execute(
            ["cargo", "metadata", "--format-version", "1", "--no-deps", "--locked"], facade.ROOT))
        facade.declared_sqlx_offline(metadata)


class SqlxResolvedShapeTests(unittest.TestCase):
    @staticmethod
    def graph(*, adapter_core="core", driver_core="core", core_kind=None):
        names = {"adapter": "batter-sqlx", "tool": "other-tool", "driver": "sqlx", "pg": "sqlx-postgres",
                 "core": "sqlx-core", "other-source": "sqlx-core", "old-core": "sqlx-core",
                 "old-driver": "sqlx", "old-pg": "sqlx-postgres", "old-adapter": "batter-sqlx"}

        def edge(pkg, kind=None):
            return {"name": names[pkg].replace("-", "_"), "pkg": pkg, "dep_kinds": [{"kind": kind}]}

        deps = {"adapter": [edge("driver"), edge("pg"), edge("old-driver", "dev")],
                "driver": [edge("pg")], "tool": [edge("old-adapter")],
                "old-adapter": [edge("old-driver")], "old-driver": [edge("old-core"), edge("old-pg")]}
        if adapter_core:
            deps["adapter"].append(edge(adapter_core, core_kind))
        if driver_core:
            deps["driver"].append(edge(driver_core))
        return {"workspace_members": ["adapter", "tool"],
                "packages": [{"id": pkg, "name": name, "version": "0.8.0" if pkg.startswith("old-") else "0.9.0"}
                             for pkg, name in names.items()],
                "resolve": {"nodes": [{"id": pkg, "deps": deps.get(pkg, [])} for pkg in names]}}

    def test_independent_graph_and_dev_edges_do_not_change_the_adapters_driver(self):
        facade.resolved_sqlx_shape(self.graph())
        facade.resolved_sqlx_shape(self.graph(adapter_core="old-core", core_kind="build"))

    def test_feature_only_edges_are_optional_when_macros_provides_offline(self):
        facade.resolved_sqlx_shape(self.graph(adapter_core=None))

    def test_mismatched_package_ids_on_the_normal_edges_are_rejected(self):
        for other in ("other-source", "old-core"):
            with self.subTest(other=other), self.assertRaisesRegex(RuntimeError, "sqlx-core package ID mismatch"):
                facade.resolved_sqlx_shape(self.graph(adapter_core=other))

    def test_a_missing_driver_edge_is_rejected(self):
        with self.assertRaisesRegex(RuntimeError, "sqlx-core package ID mismatch"):
            facade.resolved_sqlx_shape(self.graph(driver_core=None))

    def test_consumer_driver_requirement_is_exactly_the_wire_tested_version(self):
        metadata = json.loads(facade.execute(
            ["cargo", "metadata", "--format-version", "1", "--locked"], facade.ROOT))
        adapter = facade.workspace_sqlx_adapter(metadata)
        declared, = (dep for dep in adapter["dependencies"]
                     if dep["name"] == "sqlx-postgres" and dep["kind"] is None)
        node = next(node for node in metadata["resolve"]["nodes"] if node["id"] == adapter["id"])
        edge, = (edge for edge in node["deps"] if edge["name"] == "sqlx_postgres"
                 and any(kind["kind"] is None for kind in edge["dep_kinds"]))
        driver = next(pkg for pkg in metadata["packages"] if pkg["id"] == edge["pkg"])
        self.assertEqual(declared["req"], "=" + driver["version"])

    def test_the_workspace_adapter_and_driver_resolve_the_same_packages(self):
        metadata = json.loads(facade.execute(
            ["cargo", "metadata", "--format-version", "1", "--locked"], facade.ROOT))
        facade.resolved_sqlx_shape(metadata)


if __name__ == "__main__":
    unittest.main()
