import errno
import json
import os
import signal
import socket
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import sys
import unittest
from unittest import mock

from smoke_postgres import check_output, check_run, run_smoke


# Real child processes exercise the same readiness/signal protocol as the smoke.
# This fixture has no database behavior and cannot prove pool closure.
CHILD = '''
import os, signal, sys, time
mode = sys.argv[1]
def stop(signum, frame):
    print("received=" + str(signum), flush=True)
    if mode == "overflow-after":
        os.write(1, b"x" * 8192)
    if mode != "no-cleanup":
        print('INFO cleanup observed cleanup="postgres.pool" outcome=Succeeded', flush=True)
    sys.exit(1 if mode == "failed-exit" else 0)
signal.signal(signal.SIGINT, signal.SIG_IGN if mode == "ignore" else stop)
signal.signal(signal.SIGTERM, signal.SIG_IGN if mode == "ignore" else stop)
print("child-pid=" + str(os.getpid()), file=sys.stderr, flush=True)
if mode == "interrupt":
    os.kill(os.getppid(), signal.SIGINT)
if mode == "early-exit":
    sys.exit(0)
if mode == "overflow-before":
    os.write(1, b"x" * 8192)
elif mode == "partial":
    sys.stdout.write("PostgreSQL lifecycle ready")
    sys.stdout.flush()
elif mode == "trailing-fields":
    print("INFO PostgreSQL lifecycle ready field=value", flush=True)
elif mode not in ("never-ready", "interrupt"):
    # stderr, ANSI styling, CRLF, and split writes are legal tracing output.
    sys.stderr.write("INFO \\x1b[32mPostgreSQL lifecycle ")
    sys.stderr.flush()
    time.sleep(0.03)
    sys.stderr.write("ready\\x1b[0m\\r\\n")
    sys.stderr.flush()
while True:
    # CPython defers the Python callback. A signal just before pause() enters
    # its native wait can leave that callback pending until a second signal.
    # Return to the interpreter even when delivery precedes the native wait.
    time.sleep(0.01)
'''


class ExplicitDatabaseUrl(unittest.TestCase):
    arguments = {"producer": ["fixture", "request-key"]}

    @classmethod
    def setUpClass(cls):
        cls.programs = {}
        root = Path(__file__).resolve().parents[1]
        groups = [
            ("batter", ["--features", "sqlx"], "--example", ["owned_pool", "verification"]),
            ("batter-example-postgres-lifecycle", [], "--bin", ["postgres_lifecycle"]),
            ("runledger-tui", [], "--bin", ["runledger-tui"]),
            ("runledger-postgres", [], "--example", ["append_workflow_steps", "enqueue_job",
                                                    "external_gate", "schedule_job", "workflow_dag"]),
            ("runledger-runtime", [], "--example", ["producer", "worker", "worker_binary"]),
        ]
        for package, features, kind, names in groups:
            args = [arg for name in names for arg in (kind, name)]
            build = subprocess.run(["cargo", "build", "--locked", "--message-format=json",
                                    "-p", package, *features, *args], cwd=root,
                                   stdout=subprocess.PIPE, text=True, check=True, timeout=600)
            for artifact in map(json.loads, build.stdout.splitlines()):
                if artifact.get("executable") and artifact["target"]["name"] in names:
                    cls.programs[artifact["target"]["name"]] = artifact["executable"]
            if any(name not in cls.programs for name in names):
                raise AssertionError(f"missing executable for {package}")

    @staticmethod
    def environment(url, **settings):
        env = {k: v for k, v in os.environ.items() if not k.startswith(("PG", "BATTER_VERIFY_"))}
        env.update(DATABASE_URL=url, BATTER_VERIFY_REQUIRED_VERSION="1",
                   BATTER_VERIFY_REQUIRED_CHECKSUM_HEX="00", **settings)
        return env

    def test_tools_refuse_invalid_targets_before_dialing(self):
        for name, program in self.programs.items():
            for url, overrides, reason in [
                    ("postgres://probe@127.0.0.2:{port}/probe", {"PGHOSTADDR": "127.0.0.1"}, "unset PGHOSTADDR"),
                    ("postgres://127.0.0.1:{port}/", {"PGUSER": "other_database"}, "unset PGUSER"),
                    ("http://probe@127.0.0.1:{port}/probe", {}, "invalid PostgreSQL connection URL")]:
                with self.subTest(program=name, reason=reason), socket.socket() as decoy:
                    decoy.bind(("127.0.0.1", 0))
                    decoy.listen()
                    decoy.setblocking(False)
                    target = url.format(port=decoy.getsockname()[1])
                    args = ["--database-url", target] if name == "runledger-tui" else self.arguments.get(name, [])
                    result = subprocess.run([program, *args], env=self.environment(target, **overrides),
                                            capture_output=True, timeout=10)
                    self.assertEqual(result.returncode, 1, result.stderr)
                    diagnostic = "Error: process failed" if name == "postgres_lifecycle" else reason
                    self.assertIn(diagnostic.encode(), result.stderr)
                    with self.assertRaises(BlockingIOError):
                        decoy.accept()

    def test_operator_help_and_invalid_environment_keep_credentials_private(self):
        marker = "fixture_password_marker"
        url = f"postgres://probe:{marker}@localhost/probe"
        help_text = subprocess.run([self.programs["runledger-tui"], "--help"],
                                   env=self.environment(url), capture_output=True, check=True)
        self.assertIn(b"DATABASE_URL", help_text.stdout)
        self.assertNotIn(marker.encode(), help_text.stdout + help_text.stderr)
        for name, program in self.programs.items():
            with self.subTest(name=name):
                result = subprocess.run([program, *self.arguments.get(name, [])],
                                        env=self.environment(os.fsdecode(os.fsencode(url) + b"\xff")),
                                        capture_output=True, timeout=10)
                self.assertNotEqual(result.returncode, 0)
                self.assertNotIn(marker.encode(), result.stdout + result.stderr)

    def test_native_option_diagnostics_are_redacted_on_success_and_failure(self):
        program = self.programs["postgres_lifecycle"]
        markers = ("fixture_unknown_key", "fixture_query_value", "fixture_malformed_passfile")
        with tempfile.TemporaryDirectory() as directory:
            password_file = Path(directory) / "passwords"
            password_file.write_text(markers[2] + "\n*:*:*:*:test\n")
            password_file.chmod(0o600)
            for accepted in (False, True):
                with self.subTest(accepted=accepted), socket.socket() as listener:
                    listener.bind(("127.0.0.1", 0))
                    listener.listen()
                    listener.setblocking(False)
                    url = (f"postgres://probe@127.0.0.1:{listener.getsockname()[1]}/probe?"
                           f"{markers[0]}={markers[1]}")
                    if not accepted:
                        url += "&sslmode=invalid"
                    result = subprocess.run([program], env=self.environment(url, PGPASSFILE=str(password_file)),
                                            capture_output=True, timeout=12)
                    self.assertNotEqual(result.returncode, 0)
                    for marker in markers:
                        self.assertNotIn(marker.encode(), result.stdout + result.stderr)
                    if accepted:
                        connection, _ = listener.accept()
                        connection.close()
                    else:
                        with self.assertRaises(BlockingIOError):
                            listener.accept()

    def test_slow_password_lookup_exhausts_the_original_budget_before_dial(self):
        # Waiting for the reader to open the FIFO establishes that lookup actually
        # started. The silent TCP listener witnesses any subsequent pool acquisition.
        def probe(name, budget):
            with tempfile.TemporaryDirectory() as directory, socket.socket() as listener:
                fifo = Path(directory) / "passwords"
                os.mkfifo(fifo, 0o600)
                listener.bind(("127.0.0.1", 0))
                listener.listen()
                listener.setblocking(False)
                url = f"postgres://probe@127.0.0.1:{listener.getsockname()[1]}/probe"
                with subprocess.Popen([self.programs[name]], env=self.environment(url, PGPASSFILE=str(fifo), HOME=directory),
                                      stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
                    try:
                        end = time.monotonic() + 10
                        while True:
                            try:
                                writer = os.open(fifo, os.O_WRONLY | os.O_NONBLOCK)
                                break
                            except OSError as error:
                                if error.errno != errno.ENXIO or child.poll() is not None or time.monotonic() >= end:
                                    raise
                                time.sleep(0.02)
                        with os.fdopen(writer, "wb"):
                            if name == "verification":
                                # This synchronous example checks its budget as soon as I/O returns.
                                time.sleep(budget + 0.3)
                            else:
                                # Both runtime owners must finish with the reader still blocked.
                                child.communicate(timeout=budget + 3)
                        child.communicate(timeout=10)
                        self.assertNotEqual(child.returncode, 0, name)
                        with self.assertRaises(BlockingIOError, msg=name):
                            listener.accept()
                    finally:
                        if child.poll() is None:
                            child.kill()
                            child.communicate()
        with ThreadPoolExecutor(max_workers=3) as executor:
            probes = [executor.submit(probe, name, seconds) for name, seconds in
                      [("owned_pool", 5), ("postgres_lifecycle", 15), ("verification", 30)]]
            for result in probes:
                result.result()

    def test_owned_pool_observes_sigterm_during_password_lookup_before_dial(self):
        with tempfile.TemporaryDirectory() as directory, socket.socket() as listener:
            fifo = Path(directory) / "passwords"
            os.mkfifo(fifo, 0o600)
            listener.bind(("127.0.0.1", 0))
            listener.listen()
            listener.setblocking(False)
            url = f"postgres://probe@127.0.0.1:{listener.getsockname()[1]}/probe"
            with subprocess.Popen([self.programs["owned_pool"]],
                                  env=self.environment(url, PGPASSFILE=str(fifo), HOME=directory),
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
                try:
                    end = time.monotonic() + 10
                    while True:
                        try:
                            writer = os.open(fifo, os.O_WRONLY | os.O_NONBLOCK)
                            break
                        except OSError as error:
                            if error.errno != errno.ENXIO or child.poll() is not None or time.monotonic() >= end:
                                raise
                            time.sleep(0.02)
                    with os.fdopen(writer, "wb"):
                        child.send_signal(signal.SIGTERM)
                        # Exit before the five-second command deadline while the
                        # credential read is still blocked inside the kernel.
                        stdout, _ = child.communicate(timeout=3)
                        self.assertEqual(child.returncode, 1)
                        self.assertIn(b"cleanup succeeded: true", stdout)
                    with self.assertRaises(BlockingIOError):
                        listener.accept()
                finally:
                    if child.poll() is None:
                        child.kill()
                        child.communicate()

    def test_explicit_connect_options_suppresses_diagnostics_under_log_always(self):
        root = Path(__file__).resolve().parents[1]
        target = Path(os.environ.get("CARGO_TARGET_DIR", root / "target")).resolve() / "log-always-probe"
        with tempfile.TemporaryDirectory(prefix="batter-log-always-") as directory:
            crate = Path(directory)
            (crate / "src").mkdir()
            (crate / "rust-toolchain.toml").write_bytes((root / "rust-toolchain.toml").read_bytes())
            (crate / "Cargo.lock").write_bytes((root / "Cargo.lock").read_bytes())
            passfile = crate / "pgpass"
            passfile.write_text("fixture_malformed_passfile\n*:*:*:*:fixturepgpasssecret\n")
            passfile.chmod(0o600)
            (crate / "Cargo.toml").write_text(
                '[package]\nname = "log-always-probe"\nversion = "0.0.0"\nedition = "2024"\n'
                '[workspace]\nresolver = "3"\n'
                '[dependencies]\n'
                f'batter-sqlx = {{ path = {json.dumps(str(root / "crates/batter-sqlx"))} }}\n'
                'log = "0.4"\n'
                'sqlx = { version = "0.9.1", default-features = false, features = ["runtime-tokio", "postgres"] }\n'
                'tracing = { version = "0.1.44", features = ["log-always"] }\n'
                'tracing-subscriber = { version = "0.3.23", features = ["registry"] }\n'
            )
            (crate / "src/main.rs").write_text(
                'use std::sync::{Mutex, OnceLock};\n'
                'use log::{Log, Metadata, Record};\n'
                'use sqlx::ConnectOptions;\n'
                'struct Capture(Mutex<Vec<String>>);\n'
                'impl Log for Capture {\n'
                '    fn enabled(&self, _: &Metadata<\'_>) -> bool { true }\n'
                '    fn log(&self, r: &Record<\'_>) { self.0.lock().unwrap().push(format!("{} {}", r.target(), r.args())); }\n'
                '    fn flush(&self) {}\n'
                '}\n'
                'fn capture() -> &\'static Capture { static C: OnceLock<Capture> = OnceLock::new(); C.get_or_init(|| Capture(Mutex::new(Vec::new()))) }\n'
                'fn main() {\n'
                '    log::set_logger(capture()).unwrap();\n'
                '    log::set_max_level(log::LevelFilter::Trace);\n'
                '    let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());\n'
                '    let opts = batter_sqlx::low_level::explicit_connect_options(\n'
                '        "postgres://probe@127.0.0.1:5432/probe?fixture_unknown_key=fixture_query_value&options=-c%20statement_timeout%3D500ms"\n'
                '    ).unwrap();\n'
                '    assert_eq!(opts.to_url_lossy().password(), Some("fixturepgpasssecret"));\n'
                '    assert!(batter_sqlx::low_level::explicit_connect_options(\n'
                '        "postgres://probe@127.0.0.1:5432/probe?fixture_unknown_key=fixture_query_value&sslmode=invalid"\n'
                '    ).is_err());\n'
                '    tracing::warn!("caller_log_always_marker");\n'
                '    let logs = capture().0.lock().unwrap().join("\\n");\n'
                '    for secret in ["fixture_unknown_key", "fixture_query_value", "fixture_malformed_passfile", "fixturepgpasssecret"] {\n'
                '        assert!(!logs.contains(secret), "leaked {secret}: {logs}");\n'
                '    }\n'
                '    assert!(logs.contains("caller_log_always_marker"), "log-always bridge inactive: {logs}");\n'
                '}\n'
            )
            env = {k: v for k, v in os.environ.items() if not k.startswith("PG")}
            env["PGPASSFILE"] = str(passfile)
            result = subprocess.run(
                ["cargo", "run", "--offline", "--target-dir", str(target)],
                cwd=crate, env=env, capture_output=True, text=True, timeout=180,
            )
            self.assertEqual(result.returncode, 0, result.stderr)


class ExitEvidence(unittest.TestCase):
    def test_completed_lifecycle_is_accepted(self):
        check_output(0, 'PostgreSQL lifecycle ready\n'
                        'INFO cleanup observed cleanup="postgres.pool" outcome=Succeeded\n')

    def test_failure_status_is_not_hidden_by_successful_cleanup(self):
        with self.assertRaisesRegex(RuntimeError, "status 1"):
            check_output(1, 'PostgreSQL lifecycle ready\n'
                            'INFO cleanup observed cleanup="postgres.pool" outcome=Succeeded\n')

    def test_exit_before_readiness_is_rejected(self):
        with self.assertRaisesRegex(RuntimeError, "initialized"):
            check_output(0, 'INFO cleanup observed cleanup="postgres.pool" outcome=Succeeded\n')

    def test_failed_or_unrelated_cleanup_is_rejected(self):
        for cleanup in ['cleanup="postgres.pool" outcome=Failed',
                        'cleanup="other" outcome=Succeeded']:
            with self.subTest(cleanup=cleanup), self.assertRaisesRegex(RuntimeError, "pool cleanup"):
                check_output(0, f'PostgreSQL lifecycle ready\nWARN cleanup observed {cleanup}\n')


class ProcessEvidence(unittest.TestCase):
    def run_child(self, mode, signum=signal.SIGTERM, **bounds):
        options = dict(startup_timeout=3, shutdown_timeout=3,
                       output_limit=4096, reap_allowance=2)
        options.update(bounds)
        result = run_smoke([sys.executable, "-c", CHILD, mode], signum, **options)
        self.assertTrue(result.reaped, result.metadata())
        self.assertTrue(result.output_eof, result.metadata())
        self.assertLessEqual(len(result.stdout) + len(result.stderr), options["output_limit"])
        pids = [int(line.removeprefix(b"child-pid=")) for line in result.stderr.splitlines()
                if line.startswith(b"child-pid=")]
        if not result.overflow:
            self.assertEqual(len(pids), 1, result.metadata())
        for pid in pids:
            with self.assertRaises(ChildProcessError):
                os.waitpid(pid, os.WNOHANG)
        return result

    def test_readiness_then_each_signal_and_cleanup(self):
        for signum in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(signum=signum):
                result = self.run_child("success", signum)
                check_run(result)
                self.assertIn(f"received={signum}", result.output)

    def test_child_installs_sigint_handler_after_inherited_ignore(self):
        previous = signal.signal(signal.SIGINT, signal.SIG_IGN)
        try:
            result = self.run_child("success", signal.SIGINT)
            check_run(result)
            self.assertIn(f"received={signal.SIGINT}", result.output)
            self.assertEqual(signal.getsignal(signal.SIGINT), signal.SIG_IGN)
        finally:
            signal.signal(signal.SIGINT, previous)

    def test_absent_or_partial_readiness_times_out_without_signal(self):
        for mode in ("never-ready", "partial"):
            with self.subTest(mode=mode):
                result = self.run_child(mode, startup_timeout=1)
                self.assertTrue(result.watchdog)
                self.assertIn("readiness-timeout", result.errors)
                self.assertEqual(result.status, -signal.SIGKILL)
                self.assertNotIn("received=", result.output)
                if mode == "partial":
                    self.assertEqual(result.stdout, b"PostgreSQL lifecycle ready")
                with self.assertRaisesRegex(RuntimeError, "Incomplete"):
                    check_run(result)

    def test_exit_before_readiness_is_not_a_timeout_or_success(self):
        result = self.run_child("early-exit")
        self.assertEqual(result.status, 0)
        self.assertFalse(result.watchdog)
        self.assertIn("exited-before-readiness", result.errors)
        with self.assertRaisesRegex(RuntimeError, "Incomplete"):
            check_run(result)

    def test_output_overflow_cannot_pass_before_or_after_readiness(self):
        for mode in ("overflow-before", "overflow-after"):
            with self.subTest(mode=mode):
                result = self.run_child(mode)
                self.assertTrue(result.overflow)
                self.assertFalse(result.watchdog)
                if mode == "overflow-before":
                    self.assertIn("readiness-output-overflow", result.errors)
                    self.assertNotIn("received=", result.output)
                else:
                    self.assertEqual(result.status, 0)
                with self.assertRaisesRegex(RuntimeError, "Incomplete"):
                    check_run(result)

    def test_shutdown_has_its_own_deadline_and_forces_reaping(self):
        real_kill = os.kill
        for stopped in (False, True):
            with self.subTest(stopped=stopped):
                requested = []

                def send_signal(pid, signum):
                    # The owner retains this direct child's PID until reaping.
                    # SIGSTOP models a ready child that cannot run a callback;
                    # the owner's SIGKILL must still terminate and reap it.
                    if stopped:
                        real_kill(pid, signal.SIGSTOP)
                    real_kill(pid, signum)
                    requested.append(signum)

                with mock.patch("scheduling_process.os.kill", side_effect=send_signal):
                    result = self.run_child("ignore", startup_timeout=10, shutdown_timeout=0.15)
                self.assertEqual(requested, [signal.SIGTERM])
                self.assertEqual(result.errors, ())
                self.assertTrue(result.watchdog)
                self.assertEqual(result.status, -signal.SIGKILL)
                self.assertLess(result.elapsed_seconds, 5)
                with self.assertRaisesRegex(RuntimeError, "Incomplete"):
                    check_run(result)

    def test_parent_interrupt_during_readiness_still_kills_and_reaps(self):
        previous = signal.signal(signal.SIGINT, signal.default_int_handler)
        try:
            result = self.run_child("interrupt")
            self.assertEqual(result.errors, ("interrupted",))
            self.assertFalse(result.watchdog)
            self.assertEqual(result.status, -signal.SIGKILL)
            self.assertNotIn("received=", result.output)
            self.assertNotIn("PostgreSQL lifecycle ready", result.output)
            self.assertIs(signal.getsignal(signal.SIGINT), signal.default_int_handler)
            with self.assertRaisesRegex(RuntimeError, "Incomplete"):
                check_run(result)
        finally:
            signal.signal(signal.SIGINT, previous)

    def test_readiness_followed_by_fields_does_not_match_the_line_suffix(self):
        result = self.run_child("trailing-fields", startup_timeout=1)
        self.assertIn(b"INFO PostgreSQL lifecycle ready field=value\n", result.stdout)
        self.assertEqual(result.errors, ("readiness-timeout",))
        self.assertTrue(result.watchdog)
        self.assertEqual(result.status, -signal.SIGKILL)
        self.assertNotIn("received=", result.output)
        with self.assertRaisesRegex(RuntimeError, "Incomplete"):
            check_run(result)

    def test_successful_signal_delivery_does_not_replace_exit_and_cleanup_checks(self):
        for mode in ("failed-exit", "no-cleanup"):
            with self.subTest(mode=mode):
                result = self.run_child(mode)
                self.assertFalse(result.watchdog)
                self.assertIn(f"received={signal.SIGTERM}", result.output)
                self.assertEqual(result.status, 1 if mode == "failed-exit" else 0)
                with self.assertRaisesRegex(RuntimeError, "Incomplete|pool cleanup"):
                    check_run(result)


if __name__ == "__main__":
    unittest.main()
