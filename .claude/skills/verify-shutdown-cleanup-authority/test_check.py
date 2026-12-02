"""Exercise cache publication and failure replay without downloading TLC."""

import hashlib
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import time
import unittest


SKILL = Path(__file__).resolve().parent
JAR = b"test TLC artifact"


class CheckerTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name) / "source"
        self.skill = self.root / ".claude/skills" / SKILL.name
        (self.skill / "model").mkdir(parents=True)
        shutil.copy(SKILL / "model/CleanupAuthority.cfg", self.skill / "model")
        script = (SKILL / "check.sh").read_text().splitlines(keepends=True)
        self.checker = self.skill / "check.sh"
        self.checker.write_text("".join(
            f'tlc_sha256="{hashlib.sha256(JAR).hexdigest()}"\n'
            if line.startswith("tlc_sha256=") else line for line in script
        ))
        (self.skill / "SKILL.md").touch()
        self.source = self.root / "src/lib.rs"
        self.source.parent.mkdir()
        self.source.write_text("let anchored = true;\n")
        (self.skill / "anchors.tsv").write_text("src/lib.rs\t1\tlet anchored = true;\tExampleAction\n")
        self.jar = self.root / "cache/tla2tools.jar"
        self.jar.parent.mkdir()
        java = self.program("java", '''#!/bin/sh
while [ "$1" != -config ]; do shift; done
[ -f "$2" ] || exit 150
if grep -q 'MaxTime = 2' "$2"; then
  echo 'Error: Invariant FrozenRecordsHonorClock is violated.'
  echo 'State 1: <Initial predicate>'
  exit 12
fi
echo '1 states generated, 1 distinct states found, 0 states left on queue.'
''')
        self.env = {**os.environ, "JAVA": str(java), "PATH": f"{self.root}:{os.environ['PATH']}",
                    "TLA2TOOLS_JAR": "cache/tla2tools.jar"}

    def program(self, name, body):
        script = self.root / name
        script.write_text(body)
        script.chmod(0o755)
        return script

    def start(self, *args):
        proc = subprocess.Popen(["bash", self.checker, *args], cwd=self.root, env=self.env,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                                start_new_session=True)
        self.addCleanup(self.stop, proc)
        return proc

    @staticmethod
    def stop(proc):
        if proc.stdout.closed and proc.poll() is not None:
            return
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        proc.communicate(timeout=5)

    def test_timeout_releases_output_held_by_a_downloader(self):
        self.program("curl", '#!/bin/sh\ntouch waiting\nexec sleep 60\n')
        proc = self.start()
        deadline = time.monotonic() + 5
        while not (self.root / "waiting").exists():
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.01)
        # Simulate the parent exiting while its downloader still owns stdout.
        proc.kill()
        proc.wait(timeout=5)
        with self.assertRaises(subprocess.TimeoutExpired):
            proc.communicate(timeout=0.1)
        self.stop(proc)
        self.assertTrue(proc.stdout.closed)

    def test_baseline_requires_every_mutant_rule(self):
        self.jar.write_bytes(JAR)
        cfg = self.skill / "model/CleanupAuthority.cfg"
        original = cfg.read_text()
        for replacement in ("", "  " + chr(92) + "* FrozenRecordsHonorClock"):
            with self.subTest(replacement=replacement):
                cfg.write_text(original.replace("  FrozenRecordsHonorClock", replacement))
                proc = self.start("--mutants")
                output = proc.communicate(timeout=20)[0]
                self.assertEqual(proc.returncode, 2, output)
                self.assertIn("Missing required baseline invariant: FrozenRecordsHonorClock", output)

    def test_exit_zero_requires_evidence_of_a_completed_model(self):
        self.jar.write_bytes(JAR)
        for claimed in ("", "0 states generated, 0 distinct states found, 0 states left on queue."):
            with self.subTest(claimed=claimed):
                self.program("java", f"#!/bin/sh\necho '{claimed}'\n")
                proc = self.start()
                output = proc.communicate(timeout=20)[0]
                self.assertEqual(proc.returncode, 2, output)
                self.assertIn("Missing TLC completion summary", (self.skill / "last-failure.out").read_text())

    def test_deep_replay_retains_failing_configuration(self):
        self.jar.write_bytes(JAR)
        proc = self.start("--deep")
        output = proc.communicate(timeout=20)[0]
        self.assertEqual(proc.returncode, 1, output)
        replay, = self.skill.glob("last-failure.*/Trace.cfg")
        original = (self.skill / "model/CleanupAuthority.cfg").read_text()
        expected = (original.replace("{a, b}", "{a}").replace("MaxTime = 1", "MaxTime = 2")
                    .replace("SYMMETRY ComponentSymmetry\n", ""))
        self.assertEqual(replay.read_text(), expected)
        self.assertIn("Replay this violation with one runtime", output)

    def log_configs(self, fail_when="false"):
        """Replace TLC with a program that records the shape of every configuration."""
        self.program("java", f'''#!/bin/sh
while [ "$1" != -config ]; do shift; done
shape="$(sed -n 's/^  Components = //p; s/^  MaxTime = //p; s/^  Mutation = //p; s/^  QuietPeers = //p; s/^SYMMETRY.*/symmetric/p' "$2" | tr '\\n' ' ')"
echo "$shape" >> "{self.root}/configs.log"
if {fail_when}; then
  echo "Error: Invariant $(tail -1 "$2" | tr -d ' ') is violated."
  exit 12
fi
echo '1 states generated, 1 distinct states found, 0 states left on queue.'
''')
        return self.root / "configs.log"

    def test_default_runs_only_the_reduced_shapes(self):
        self.jar.write_bytes(JAR)
        log = self.log_configs()
        proc = self.start()
        output = proc.communicate(timeout=20)[0]
        self.assertEqual(proc.returncode, 0, output)
        self.assertEqual(log.read_text().splitlines(),
                         ['{a} 1 "none" {} ', '{a, b} 1 "none" {b} '])
        self.assertIn("skip two unrestricted runtimes", output)

    def test_deep_and_full_add_larger_explorations_after_the_reduced_ones(self):
        self.jar.write_bytes(JAR)
        log = self.log_configs()
        proc = self.start("--full", "--deep")
        output = proc.communicate(timeout=20)[0]
        self.assertEqual(proc.returncode, 0, output)
        self.assertEqual(log.read_text().splitlines(), [
            '{a} 1 "none" {} ', '{a, b} 1 "none" {b} ',
            '{a} 2 "none" {} ', '{a, b} 2 "none" {b} ',
            '{a, b} 1 "none" {} symmetric ',
        ])
        self.assertNotIn("skip", output)

    def test_quiet_peer_violation_skips_larger_explorations_and_keeps_its_shape(self):
        self.jar.write_bytes(JAR)
        log = self.log_configs("grep -q 'QuietPeers = {b}' \"$2\"")
        proc = self.start("--full")
        output = proc.communicate(timeout=20)[0]
        self.assertEqual(proc.returncode, 1, output)
        self.assertEqual(len(log.read_text().splitlines()), 2)
        self.assertIn("The one-runtime check passed", output)
        replay, = self.skill.glob("last-failure.*/Trace.cfg")
        self.assertIn("  Components = {a, b}\n", replay.read_text())
        self.assertIn("  QuietPeers = {b}\n", replay.read_text())

    def test_mutant_missed_by_one_runtime_is_tried_with_the_quiet_peer(self):
        self.jar.write_bytes(JAR)
        log = self.log_configs("grep -q per_record_cutoff \"$2\" && grep -q 'QuietPeers = {b}' \"$2\"")
        proc = self.start("--mutants")
        output = proc.communicate(timeout=60)[0]
        self.assertEqual(proc.returncode, 1, output)
        self.assertIn("ok   broken variant per_record_cutoff is caught by FrozenRecordsHonorClock "
                      "(two runtimes, one a quiet peer)", output)
        self.assertIn("FAIL broken variant no_core_reconcile was not caught by "
                      "FinalizersRunOnlyWhenProvenStopped in either reduced check", output)
        self.assertEqual([line for line in log.read_text().splitlines() if "per_record_cutoff" in line],
                         ['{a} 1 "per_record_cutoff" {} ', '{a, b} 1 "per_record_cutoff" {b} '])

    def test_relative_java_and_work_directory_survive_model_chdir(self):
        self.jar.write_bytes(JAR)
        (self.root / "work").mkdir()
        self.env.update(JAVA="./java", TMPDIR="work")
        proc = self.start("--deep")
        output = proc.communicate(timeout=20)[0]
        self.assertEqual(proc.returncode, 1, output)
        self.assertIn("Replay this violation with one runtime", output)

    def test_deep_rewrites_reformatted_bound_and_rejects_ambiguous_baselines(self):
        self.jar.write_bytes(JAR)
        cfg = self.skill / "model/CleanupAuthority.cfg"
        original = cfg.read_text()
        for assignment, expected in [
            ("MaxTime  =  1  " + chr(92) + "* two instants", 1),
            ("MaxTime = 2", 2),
            ("MaxTime = 1\n  MaxTime = 1", 2),
        ]:
            with self.subTest(assignment=assignment):
                cfg.write_text(original.replace("MaxTime = 1", assignment))
                proc = self.start("--deep")
                output = proc.communicate(timeout=20)[0]
                self.assertEqual(proc.returncode, expected, output)
                self.assertIn("Replay this violation" if expected == 1 else "Invalid baseline bounds", output)

    def test_initial_state_failure_preserves_diagnostics(self):
        self.jar.write_bytes(JAR)
        self.program("java", "#!/bin/sh\necho 'Error: Invariant TypeOK is violated by the initial state:'\nexit 12\n")
        proc = self.start()
        output = proc.communicate(timeout=20)[0]
        self.assertEqual(proc.returncode, 1, output)
        self.assertIn("rule TypeOK is broken", output)
        self.assertIn("Replay this violation with one runtime", output)

    def test_missing_work_directory_has_setup_status(self):
        self.jar.write_bytes(JAR)
        self.env["TMPDIR"] = str(self.root / "missing")
        proc = self.start("--mutants")
        output = proc.communicate(timeout=20)[0]
        self.assertEqual(proc.returncode, 2, output)
        self.assertIn("mktemp", output)

    def test_curl_failure_has_setup_status(self):
        self.program("curl", "#!/bin/sh\nexit 22\n")
        proc = self.start()
        output = proc.communicate(timeout=20)[0]
        self.assertEqual(proc.returncode, 2, output)
        self.assertEqual(list(self.jar.parent.iterdir()), [])

    def test_mutant_execution_error_saves_the_config_and_tlc_output(self):
        self.jar.write_bytes(JAR)
        self.program("java", """#!/bin/sh
while [ "$1" != -config ]; do shift; done
if grep -q no_core_reconcile "$2"; then echo 'Error parsing mutant fixture'; exit 150; fi
echo '1 states generated, 1 distinct states found, 0 states left on queue.'
""")
        proc = self.start("--mutants")
        output = proc.communicate(timeout=20)[0]
        self.assertEqual(proc.returncode, 2, output)
        diagnostic, = self.skill.glob("last-failure.*/tlc.out")
        self.assertIn("Error parsing mutant fixture", diagnostic.read_text())
        self.assertIn("no_core_reconcile", diagnostic.with_name("Mutation.cfg").read_text())

    def test_bad_download_never_occupies_cache(self):
        self.program("curl", '#!/bin/sh\nprintf corrupt > "$3"\n')
        proc = self.start()
        output = proc.communicate(timeout=20)[0]
        self.assertEqual(proc.returncode, 2, output)
        self.assertEqual(list(self.jar.parent.iterdir()), [])

    def test_previous_corrupt_managed_cache_is_repaired(self):
        del self.env["TLA2TOOLS_JAR"]
        self.env["XDG_CACHE_HOME"] = str(self.root / "cache")
        cache = self.root / "cache/batter-formal/tla2tools-1.7.4.jar"
        cache.parent.mkdir()
        cache.write_bytes(b"partial")
        self.program("curl", '#!/bin/sh\nprintf "test TLC artifact" > "$3"\n')
        proc = self.start()
        output = proc.communicate(timeout=20)[0]
        self.assertEqual(proc.returncode, 0, output)
        self.assertEqual(cache.read_bytes(), JAR)

    def test_concurrent_first_downloads_publish_only_verified_content(self):
        self.program("curl", '''#!/bin/sh
printf 'test TLC ' > "$3"
touch "started.$$"
while [ "$(ls started.* | wc -l)" -lt 2 ]; do sleep 0.02; done
printf artifact >> "$3"
''')
        procs = [self.start(), self.start()]
        for proc in procs:
            output = proc.communicate(timeout=20)[0]
            self.assertEqual(proc.returncode, 0, output)
        self.assertEqual(self.jar.read_bytes(), JAR)
        self.assertEqual(list(self.jar.parent.iterdir()), [self.jar])

    def test_empty_anchor_inventory_fails_before_success(self):
        for inventory in ("", "# file\tcount\texact text\tmodel element\n\n"):
            with self.subTest(inventory=inventory):
                (self.skill / "anchors.tsv").write_text(inventory)
                proc = self.start("--anchors")
                output = proc.communicate(timeout=20)[0]
                self.assertEqual(proc.returncode, 2, output)
                self.assertIn("no source anchors", output)
                self.assertNotIn("ok   anchors", output)

    def test_last_anchor_without_newline_is_checked(self):
        anchors = self.skill / "anchors.tsv"
        valid = anchors.read_text().rstrip("\n")
        for inventory, expected, message in (
            (valid, 0, "ok   anchors"),
            (valid + "\nsrc/missing.rs\t1\tmissing\tSecondAction", 2, "ANCHOR  src/missing.rs"),
        ):
            with self.subTest(inventory=inventory):
                anchors.write_text(inventory)
                proc = self.start("--anchors")
                output = proc.communicate(timeout=20)[0]
                self.assertEqual(proc.returncode, expected, output)
                self.assertIn(message, output)

    def test_source_archive_checks_its_own_anchors_inside_another_checkout(self):
        subprocess.run(["git", "init", "-q", self.root.parent], check=True)
        (self.skill / "SKILL.md").write_text("Sync commit: `deadbeef`\n")
        proc = self.start("--anchors")
        output = proc.communicate(timeout=20)[0]
        self.assertEqual(proc.returncode, 0, output)
        self.assertIn("ok   anchors", output)
        self.assertIn("skip sync-commit comparison", output)

        self.source.write_text("changed\n")
        proc = self.start("--anchors")
        output = proc.communicate(timeout=20)[0]
        self.assertEqual(proc.returncode, 2, output)
        self.assertIn("ANCHOR  src/lib.rs", output)

    def record_sync_commit(self):
        subprocess.run(["git", "init", "-q", self.root], check=True)
        subprocess.run(["git", "-C", self.root, "add", "src/lib.rs"], check=True)
        subprocess.run(
            ["git", "-C", self.root, "-c", "user.name=test", "-c", "user.email=test@example.com",
             "commit", "--no-gpg-sign", "-q", "-m", "initial"],
            check=True,
        )
        head = subprocess.run(
            ["git", "-C", self.root, "rev-parse", "HEAD"],
            check=True, capture_output=True, text=True,
        ).stdout.strip()
        (self.skill / "SKILL.md").write_text(f"Sync commit: `{head}`\n")
        return head

    def test_unreadable_index_fails_the_sync_comparison(self):
        head = self.record_sync_commit()
        index = self.root / "invalid-index"
        index.write_bytes(b"invalid index")
        self.env["GIT_INDEX_FILE"] = str(index)
        proc = self.start("--anchors")
        output = proc.communicate(timeout=20)[0]
        self.assertIn("ok   anchors", output)
        self.assertEqual(proc.returncode, 2, output)
        self.assertIn(f"FAIL: cannot compare covered files with sync commit '{head}'", output)

    def test_anchors_mode_runs_without_java_or_tlc(self):
        del self.env["JAVA"]
        del self.env["TLA2TOOLS_JAR"]
        for tool in ("java", "mise", "curl"):
            self.program(tool, "#!/bin/sh\nexit 99\n")
        self.record_sync_commit()

        proc = self.start("--anchors")
        output = proc.communicate(timeout=20)[0]
        self.assertEqual(proc.returncode, 0, output)
        self.assertIn("ok   anchors", output)
        self.assertNotIn("NOTE:", output)

        self.source.write_text("let anchored = true;\nlet extra = 1;\n")
        proc = self.start("--anchors")
        output = proc.communicate(timeout=20)[0]
        self.assertEqual(proc.returncode, 0, output)
        self.assertIn("NOTE: covered files changed since sync commit", output)
        self.assertIn("  src/lib.rs", output)

        self.source.write_text("let anchored = false;\n")
        proc = self.start("--anchors")
        output = proc.communicate(timeout=20)[0]
        self.assertEqual(proc.returncode, 2, output)
        self.assertIn("ANCHOR  src/lib.rs", output)

    def test_anchors_mode_rejects_exploration_flags_and_invalid_sync_commits(self):
        subprocess.run(["git", "init", "-q", self.root], check=True)
        for flag in ("--mutants", "--deep", "--full"):
            with self.subTest(flag=flag):
                proc = self.start("--anchors", flag)
                output = proc.communicate(timeout=20)[0]
                self.assertEqual(proc.returncode, 2, output)
                self.assertIn("--anchors cannot be combined", output)

        (self.skill / "SKILL.md").write_text("Sync commit: `not-a-sha`\n")
        proc = self.start("--anchors")
        output = proc.communicate(timeout=20)[0]
        self.assertEqual(proc.returncode, 2, output)
        self.assertIn("malformed Sync commit", output)

        (self.skill / "SKILL.md").write_text("Sync commit: `deadbeefdeadbeefdeadbeefdeadbeefdeadbeef`\n")
        proc = self.start("--anchors")
        output = proc.communicate(timeout=20)[0]
        self.assertEqual(proc.returncode, 2, output)
        self.assertIn("is not in this repository", output)


if __name__ == "__main__":
    unittest.main()
