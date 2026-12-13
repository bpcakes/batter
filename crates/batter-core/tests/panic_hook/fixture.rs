include!("../../../../test-support/process/spawn.rs");

use crate::{
    capture::Capture,
    child::{SECRET, SECRET_CORE},
    evidence::Output,
    launch,
};
use std::{
    io::{self, Write},
    process::{Child, Command, ExitStatus},
    thread,
    time::{Duration, Instant},
};

const GUARD: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(5);
const SITE_PREFIX: &str = "batter-fixture:site:";

#[derive(Clone, Copy, Default)]
pub(crate) struct Launch {
    pub(crate) backtrace: Option<&'static str>,
    pub(crate) descriptor_limit: Option<u32>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Exit {
    Success,
    UncaughtPanic,
}

pub(crate) struct Finished {
    scenario: &'static str,
    status: ExitStatus,
    stdout: Output,
    stderr: Output,
}

pub(crate) fn run(scenario: &'static str, launch: Launch) -> Finished {
    let (input, mut authority) = with_spawn_lock(io::pipe).expect("launch pipe");
    let (stdout, stdout_writer) = with_spawn_lock(io::pipe).expect("stdout pipe");
    let (stderr, stderr_writer) = with_spawn_lock(io::pipe).expect("stderr pipe");
    let test_binary = std::env::current_exe().expect("test binary path");
    let mut command = match launch.descriptor_limit {
        None => Command::new(test_binary),
        Some(limit) => {
            // `exec` keeps the shell's process ID, which the launch line names.
            let mut shell = Command::new("/bin/sh");
            shell
                .arg("-c")
                .arg(format!("ulimit -n {limit} && exec \"$0\" \"$@\""))
                .arg(test_binary);
            shell
        }
    };
    command
        .args(launch::CHILD_ARGS)
        .env("RUST_BACKTRACE", launch.backtrace.unwrap_or("0"))
        .stdin(input)
        .stdout(stdout_writer)
        .stderr(stderr_writer);
    let stdout = Capture::start(stdout).expect("stdout capture");
    let stderr = Capture::start(stderr).expect("stderr capture");
    let spawned = with_spawn_lock(|| command.spawn());
    // Command retains its pipe ends after spawn; drop them so each capture
    // thread observes EOF once the child is reaped.
    drop(command);
    let mut child = Running {
        child: spawned.expect("spawn fixture child"),
        stdout,
        stderr,
        scenario,
    };
    let line = format!("batter-fixture-v1 {} {scenario}\n", child.child.id());
    if let Err(error) = authority.write_all(line.as_bytes()) {
        child.fail(&format!("launch authorization failed: {error}"));
    }
    // The child's only stdin writer stays open until it exits: its EOF would
    // tell the child that this parent is gone.
    let finished = child.finish();
    drop(authority);
    finished
}

struct Running {
    child: Child,
    stdout: Capture,
    stderr: Capture,
    scenario: &'static str,
}

impl Running {
    fn finish(mut self) -> Finished {
        let deadline = Instant::now() + GUARD;
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() >= deadline => self.fail("child did not exit"),
                Ok(None) => thread::sleep(POLL),
                Err(error) => self.fail(&format!("child status unavailable: {error}")),
            }
        };
        let stdout = match self.stdout.finish() {
            Ok(output) => output,
            Err(error) => self.fail(&format!("stdout capture failed: {error}")),
        };
        let stderr = match self.stderr.finish() {
            Ok(output) => output,
            Err(error) => self.fail(&format!("stderr capture failed: {error}")),
        };
        Finished {
            scenario: self.scenario,
            status,
            stdout,
            stderr,
        }
    }

    fn fail(&mut self, reason: &str) -> ! {
        let status = self.reap();
        panic!(
            "{}: {reason}; status={status:?}; stdout={:?}; stderr={:?}",
            self.scenario,
            self.stdout.finish(),
            self.stderr.finish()
        );
    }

    fn reap(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.child.try_wait()? {
            return Ok(status);
        }
        if let Err(error) = self.child.kill() {
            return self.child.try_wait()?.ok_or(error);
        }
        self.child.wait()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // Reap before each Capture joins its reader, which needs the child's EOF.
        let _ = self.reap();
    }
}

impl Finished {
    pub(crate) fn stderr(&self) -> &Output {
        &self.stderr
    }

    pub(crate) fn status(&self) -> ExitStatus {
        self.status
    }

    pub(crate) fn fail(&self, reason: &str) -> ! {
        panic!(
            "{}: {reason}; status={:?}; stdout={:?}; stderr={:?}",
            self.scenario, self.status, self.stdout, self.stderr
        );
    }

    pub(crate) fn expect(&self, exit: Exit, required: &[&str]) -> &Self {
        let exited_as_expected = match exit {
            Exit::Success => self.status.success(),
            Exit::UncaughtPanic => self.status.code() == Some(101),
        };
        if !exited_as_expected {
            self.fail(&format!("expected {exit:?}"));
        }
        if let Err(reason) = self.stdout.validate(required, &[]) {
            self.fail(&reason);
        }
        self
    }

    pub(crate) fn sites(&self) -> Vec<String> {
        self.stdout
            .text()
            .lines()
            .filter_map(|line| line.strip_prefix(SITE_PREFIX))
            .map(str::to_owned)
            .collect()
    }

    pub(crate) fn expect_redacted(&self, panics: usize) -> &Self {
        let sites = self.sites();
        if sites.len() != panics {
            self.fail(&format!("expected {panics} recorded panic sites"));
        }
        let expected: String = sites
            .iter()
            .map(|site| format!("\na thread panicked at {site}; panic payload redacted\n"))
            .collect();
        if self.stderr.text() != expected {
            self.fail(&format!("standard error differs from {expected:?}"));
        }
        self.expect_no_secret()
    }

    pub(crate) fn expect_silent(&self, panics: usize) -> &Self {
        if self.sites().len() != panics {
            self.fail(&format!("expected {panics} recorded panic sites"));
        }
        if !self.stderr.text().is_empty() {
            self.fail("standard error is not empty");
        }
        self.expect_no_secret()
    }

    pub(crate) fn expect_no_secret(&self) -> &Self {
        for (stream, output) in [("stdout", &self.stdout), ("stderr", &self.stderr)] {
            let text = output.text();
            if text.contains(SECRET) || text.contains(SECRET_CORE) {
                self.fail(&format!("{stream} disclosed the panic payload"));
            }
        }
        self
    }
}
