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
    print('test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;')
    sys.exit(0)
if '--bins' in sys.argv:
    print(json.dumps({
        'reason': 'compiler-message', 'target': {'name': 'runledger-test-support'},
        'message': {'code': {'code': 'E0432'},
                    'message': 'unresolved import `batter::runledger::native::test_support`'},
    }))
    sys.exit(101)
source = pathlib.Path('src/main.rs').read_text()
if 'fn forge(' in source:
    print('error[E0451]: field `report` is private', file=sys.stderr)
elif 'fn discard(' in source:
    print('unused_must_use: SharedShutdownReport', file=sys.stderr)
sys.exit(101)
"""
        root_lock = (facade.ROOT / "Cargo.lock").read_bytes()
        for kind, count in (("feature", 1), ("checked-completion", 3)):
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
                                             ("runledger",), {"runledger-test-support":
                                                              "batter::runledger::native::test_support"})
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
                                     (), {"at-rest": "batter::at_rest"})
            # An enabled import must invalidate a purported rejection, even
            # after a different consumer with the same package name failed.
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()), \
                    self.assertRaisesRegex(RuntimeError, "did not fail at the intended API"):
                facade.run_negative_case(cargo, host, root_lock, parent, target,
                                         (), {"enabled-control": "batter::operation::OperationContext"})
            # A real E0432 from a sibling binary must not mask an enabled import.
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()), \
                    self.assertRaisesRegex(RuntimeError, r"\['enabled-control'\] did not fail"):
                facade.run_negative_case(cargo, host, root_lock, parent, target, (), {
                    "enabled-control": "batter::operation::OperationContext",
                    "disabled-control": "batter::at_rest",
                })
            # Nor may that successful consumer mask the next disabled import.
            facade.run_negative_case(cargo, host, root_lock, parent, target,
                                     (), {"disabled-control": "batter::at_rest"})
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

    def test_standalone_outbound_default_cannot_activate_the_operation_bridge(self):
        with patch.object(facade, "execute", return_value="batter-core v0.0.1|"), \
                self.assertRaisesRegex(RuntimeError, "must not depend on batter-core by default"):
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


class CaseLabelTests(unittest.TestCase):
    """Case directories stay one valid path component as the feature set grows."""

    def test_every_selection_names_a_directory_within_name_max(self):
        everything = tuple(sorted(facade.EXPECTED_FEATURES))
        for selected in [*facade.feature_cases(), everything]:
            label = facade.case_label(selected)
            for prefix in ("consumer-", "identity-", "negative-"):
                self.assertLessEqual(len((prefix + label).encode()), 255, selected)
            self.assertNotIn("/", label)
        # The all-features label is the one that outgrew the readable form.
        self.assertGreater(len("-".join(everything)), facade.MAX_READABLE_LABEL)
        self.assertNotEqual(facade.case_label(everything), facade.case_label(everything[:-1]))

    def test_short_selections_keep_their_readable_label(self):
        self.assertEqual(facade.case_label(()), "default")
        self.assertEqual(facade.case_label(("axum", "sqlx")), "axum-sqlx")
        self.assertEqual(facade.case_label(("runlimit-native-axum",)), "runlimit-native-axum")


class SqlxOfflineTests(unittest.TestCase):
    @staticmethod
    def metadata(*dependencies, features=None):
        return {"workspace_members": ["adapter"],
                "packages": [{"id": "adapter", "name": "batter-sqlx",
                              "dependencies": list(dependencies),
                              "features": features or {}}]}

    SQLX = {"name": "sqlx", "kind": None, "req": "=0.9.1",
            "features": ["runtime-tokio", "postgres", "migrate", "uuid"],
            "uses_default_features": False}

    @staticmethod
    def internal(name, kind=None):
        return {"name": name, "kind": kind, "req": "=0.9.1", "features": [], "uses_default_features": False}

    def test_exact_pinned_minimal_sqlx_passes_and_ignores_dev_edges(self):
        facade.declared_sqlx_offline(self.metadata(self.SQLX, self.internal("sqlx-core", kind="dev")))

    def test_any_direct_normal_internal_sqlx_dependency_is_rejected(self):
        for name in ("sqlx-core", "sqlx-postgres", "sqlx-sqlite", "sqlx-mysql", "sqlx-macros-core"):
            with self.subTest(name=name), self.assertRaisesRegex(RuntimeError, name):
                facade.declared_sqlx_offline(self.metadata(self.SQLX, self.internal(name)))

    def test_default_macros_derive_or_offline_features_are_rejected(self):
        with self.assertRaisesRegex(RuntimeError, "must not enable"):
            facade.declared_sqlx_offline(self.metadata(dict(self.SQLX, uses_default_features=True)))
        for feature in ("macros", "derive", "offline", "json"):
            bad = dict(self.SQLX, features=["runtime-tokio", "postgres", feature])
            with self.subTest(feature=feature), self.assertRaisesRegex(RuntimeError, "must not enable"):
                facade.declared_sqlx_offline(self.metadata(bad))
        for action in ("sqlx/macros", "sqlx?/offline", "sqlx/derive", "sqlx/default", "sqlx/json"):
            with self.subTest(action=action), self.assertRaisesRegex(RuntimeError, "must not forward forbidden sqlx features"):
                facade.declared_sqlx_offline(self.metadata(self.SQLX, features={"test-support": [action]}))

    def test_unpinned_or_partial_sqlx_version_requirement_is_rejected(self):
        for req in ("^0.9.1", "0.9.1", ">=0.9.1", "=0.9", "=0", "=0.9.*"):
            with self.subTest(req=req), self.assertRaisesRegex(RuntimeError, "pin sqlx by exact version"):
                facade.declared_sqlx_offline(self.metadata(dict(self.SQLX, req=req)))

    def test_the_workspace_manifest_declares_minimal_exact_pinned_sqlx(self):
        metadata = json.loads(facade.execute(
            ["cargo", "metadata", "--format-version", "1", "--no-deps", "--locked"], facade.ROOT))
        facade.declared_sqlx_offline(metadata)


class SqlxResolvedShapeTests(unittest.TestCase):
    @staticmethod
    def graph(*, direct_pg=False, driver_core="core", pg_version="0.9.1", req="=0.9.1", driver_pg_req="=0.9.1"):
        names = {"adapter": "batter-sqlx", "tool": "other-tool", "driver": "sqlx", "pg": "sqlx-postgres",
                 "core": "sqlx-core", "old-core": "sqlx-core",
                 "old-driver": "sqlx", "old-pg": "sqlx-postgres", "old-adapter": "batter-sqlx"}

        def edge(pkg, kind=None):
            return {"name": names[pkg].replace("-", "_"), "pkg": pkg, "dep_kinds": [{"kind": kind}]}

        deps = {"adapter": [edge("driver"), edge("old-driver", "dev")],
                "driver": [edge("pg")], "tool": [edge("old-adapter")],
                "old-adapter": [edge("old-driver")], "old-driver": [edge("old-core"), edge("old-pg")]}
        if direct_pg:
            deps["adapter"].append(edge("pg"))
        if driver_core:
            deps["driver"].append(edge(driver_core))
        versions = {pkg: ("0.8.0" if pkg.startswith("old-") else (pg_version if pkg == "pg" else "0.9.1"))
                    for pkg in names}
        pkg_deps = {
            "adapter": [{"name": "sqlx", "kind": None, "req": req}],
            "driver": [
                {"name": "sqlx-core", "kind": None, "req": "=0.9.1"},
                {"name": "sqlx-postgres", "kind": None, "req": driver_pg_req},
            ],
        }
        return {"workspace_members": ["adapter", "tool"],
                "packages": [{"id": pkg, "name": name, "version": versions[pkg],
                              "dependencies": pkg_deps.get(pkg, [])}
                             for pkg, name in names.items()],
                "resolve": {"nodes": [{"id": pkg, "deps": deps.get(pkg, [])} for pkg in names]}}

    def test_independent_graph_and_dev_edges_do_not_change_the_adapters_driver(self):
        facade.resolved_sqlx_shape(self.graph())

    def test_partial_or_mismatched_declared_pin_is_rejected(self):
        for req in ("=0.9", "=0", "^0.9.1", "=0.9.2"):
            with self.subTest(req=req), self.assertRaisesRegex(RuntimeError, "pin sqlx to '=' \\+ resolved version"):
                facade.resolved_sqlx_shape(self.graph(req=req))
        for driver_pg_req in ("^0.9.1", "=0.9", "=0.9.2"):
            with self.subTest(driver_pg_req=driver_pg_req), self.assertRaisesRegex(
                RuntimeError, "must pin sqlx-postgres to '=' \\+ resolved version"
            ):
                facade.resolved_sqlx_shape(self.graph(driver_pg_req=driver_pg_req))

    def test_direct_normal_internal_edge_is_rejected(self):
        with self.assertRaisesRegex(RuntimeError, "direct normal internal SQLx edges"):
            facade.resolved_sqlx_shape(self.graph(direct_pg=True))

    def test_missing_or_mismatched_driver_edges_are_rejected(self):
        with self.assertRaisesRegex(RuntimeError, "sqlx-core package count mismatch"):
            facade.resolved_sqlx_shape(self.graph(driver_core=None))
        with self.assertRaisesRegex(RuntimeError, "sqlx-postgres version differs"):
            facade.resolved_sqlx_shape(self.graph(pg_version="0.9.2"))

    def test_consumer_driver_requirement_is_exactly_the_wire_tested_version(self):
        metadata = json.loads(facade.execute(
            ["cargo", "metadata", "--format-version", "1", "--locked"], facade.ROOT))
        adapter = facade.workspace_sqlx_adapter(metadata)
        declared, = (dep for dep in adapter["dependencies"]
                     if dep["name"] == "sqlx" and dep["kind"] is None)
        node = next(node for node in metadata["resolve"]["nodes"] if node["id"] == adapter["id"])
        edge, = (edge for edge in node["deps"] if edge["name"] == "sqlx"
                 and any(kind["kind"] is None for kind in edge["dep_kinds"]))
        driver = next(pkg for pkg in metadata["packages"] if pkg["id"] == edge["pkg"])
        self.assertEqual(declared["req"], "=" + driver["version"])

    def test_the_workspace_adapter_and_driver_resolve_the_same_packages(self):
        metadata = json.loads(facade.execute(
            ["cargo", "metadata", "--format-version", "1", "--locked"], facade.ROOT))
        facade.resolved_sqlx_shape(metadata)

    def test_isolated_sqlx_consumer_graph_rejects_forwarded_macros_and_offline_features(self):
        def consumer_graph(selected, *, sqlx_features=("runtime-tokio", "postgres", "migrate", "uuid")):
            pkgs = ["consumer", "batter-core", "batter-sqlx", "sqlx"]
            if "sqlx-test-support" in selected:
                pkgs += ["batter-test-support", "postgres-test-harness"]
            if "runlimit-postgres" in selected:
                pkgs += ["batter-runlimit", "runlimit-core", "runlimit-postgres"]
            packages = [{"id": p, "name": p, "version": "0.9.1", "source": None} for p in pkgs]
            nodes = []
            for p in pkgs:
                features = list(sqlx_features) if p == "sqlx" else []
                deps = ([{"pkg": child, "dep_kinds": [{"kind": None}]} for child in pkgs if child != "consumer"]
                        if p == "consumer" else [])
                nodes.append({"id": p, "features": features, "deps": deps})
            return {"packages": packages, "resolve": {"root": "consumer", "nodes": nodes}}

        facade.check_graph(consumer_graph(("sqlx",)), ("sqlx",), set())
        facade.check_graph(consumer_graph(("sqlx-test-support",)), ("sqlx-test-support",), set())
        for selected in (("sqlx",), ("sqlx-test-support",)):
            for feature in ("macros", "offline", "derive", "default", "json", "sqlx-macros"):
                with self.subTest(selected=selected, feature=feature), self.assertRaisesRegex(
                    RuntimeError, "SQLx-only consumer graph enabled forbidden SQLx features"
                ):
                    facade.check_graph(
                        consumer_graph(selected, sqlx_features=("postgres", feature)), selected, set()
                    )
        # Bridges whose native crates use SQLx macros continue to pass.
        facade.check_graph(
            consumer_graph(("sqlx", "runlimit-postgres"), sqlx_features=("postgres", "macros")),
            ("sqlx", "runlimit-postgres"), set(),
        )

        def build_tree(sqlx_f="migrate,postgres,runtime-tokio,sqlx-postgres,uuid",
                       core_f="_rt-tokio,crc,default,migrate,sha2,tokio,tokio-stream,uuid",
                       pg_f="migrate,uuid", serde_f="alloc,default,std", extra=""):
            lines = [f"sqlx v0.9.1|{sqlx_f}", f"sqlx-core v0.9.1|{core_f}",
                     f"sqlx-postgres v0.9.1|{pg_f}", f"serde_json v1.0.154|{serde_f}"]
            if extra:
                lines.append(extra)
            return "\n".join(lines)

        facade.check_sqlx_consumer_tree(build_tree(), ("sqlx-test-support",))
        axum_tree = build_tree(serde_f="alloc,default,raw_value,std")
        for bridge in ("axum", "flags-axum"):
            selected = (bridge, "sqlx")
            self.assertTrue(facade.is_sqlx_only_consumer(selected))
            facade.check_sqlx_consumer_tree(axum_tree, selected)
        with self.assertRaisesRegex(RuntimeError, "serde_json/raw_value"):
            facade.check_sqlx_consumer_tree(axum_tree, ("flags", "sqlx"))
        for bridge in ("flags-postgres", "flags-runledger"):
            self.assertFalse(facade.is_sqlx_only_consumer((bridge, "sqlx")))
        for bad_tree, pattern in (
            (build_tree(extra="sqlx-macros v0.9.1|macros,postgres"), "compiled sqlx-macros"),
            (build_tree(sqlx_f="macros,postgres"), "forbidden sqlx features"),
            (build_tree(sqlx_f="json,postgres"), "forbidden sqlx features"),
            (build_tree(core_f="migrate,offline"), "sqlx-core/offline"),
            (build_tree(core_f="json,migrate"), "sqlx-core/json"),
            (build_tree(pg_f="migrate,offline"), "sqlx-postgres/offline"),
            (build_tree(pg_f="json,migrate"), "sqlx-postgres/json"),
            (build_tree(serde_f="alloc,default,raw_value,std"), "serde_json/raw_value"),
        ):
            with self.subTest(pattern=pattern), self.assertRaisesRegex(RuntimeError, pattern):
                facade.check_sqlx_consumer_tree(bad_tree, ("sqlx-test-support",))


if __name__ == "__main__":
    unittest.main()
