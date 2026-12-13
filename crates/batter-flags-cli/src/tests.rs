#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(
    clippy::expect_used,
    reason = "shared fixture launch fails by panicking"
)]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]
#![allow(clippy::unreachable, reason = "only the parent selects fixture names")]
#![allow(
    clippy::panic,
    reason = "the panic fixture must unwind through the runtime owner"
)]
#![allow(
    dead_code,
    reason = "shared process support; this suite uses part of it"
)]

#[path = "../../../test-support/process/capture.rs"]
mod capture;
#[path = "../../../test-support/process/evidence.rs"]
mod evidence;
#[path = "../../../test-support/process/launch.rs"]
mod launch;
#[path = "../../../test-support/process/timing.rs"]
mod timing;
#[path = "../../../test-support/process/watchdog.rs"]
mod watchdog;

use super::{Cli, Endpoint, Output, Report, commands::Command, on_runtime, plan, run_prepared};
use clap::Parser;
use std::{io::Write, net::TcpListener, sync::mpsc, time::Duration};
use timing::WaitPolicy;
use watchdog::{ChildRun, ExpectedExit};

#[derive(Clone, Copy)]
enum End {
    Deadline,
    Signal(&'static str),
}

enum Scenario {
    Options(End),
    Preflight(End),
    RuntimePanic,
    OptionsPanic,
}

#[test]
fn a_release_checks_floors_only_on_success_or_no_change() {
    use batter_flags_core::Version;
    use batter_flags_postgres::{
        CommitUncertainty, Deferral, Refusal, UndeclaredBasis, WriteOutcome,
    };
    use plan::AfterWrite::{FloorWarning, Nothing};

    let write_id = "1/00000000-0000-0000-0000-000000000001".parse().unwrap();
    let version = Version::new(1);
    for outcome in [
        WriteOutcome::Written {
            write_id,
            previous: None,
            live_declaring: 1,
            deferral: Deferral::default(),
        },
        WriteOutcome::WrittenUndeclared {
            write_id,
            basis: UndeclaredBasis::NoLiveDeclarer,
            deferral: Deferral::default(),
        },
        WriteOutcome::Unchanged { version },
    ] {
        assert_eq!(FloorWarning.for_outcome(&outcome), FloorWarning);
        assert_eq!(Nothing.for_outcome(&outcome), Nothing);
    }
    for outcome in [
        WriteOutcome::RevisionMismatch {
            current: version,
            head: version,
        },
        WriteOutcome::Refused(Refusal::Archived),
        WriteOutcome::Uncertain {
            proposed_write_id: write_id,
            cause: CommitUncertainty::Deadline,
        },
    ] {
        assert_eq!(FloorWarning.for_outcome(&outcome), Nothing);
        assert_eq!(Nothing.for_outcome(&outcome), Nothing);
    }
}

#[test]
fn operator_help_explains_guards_rollout_and_the_command_deadline() {
    for flag in ["-h", "--help"] {
        let help = |args: &[&str]| {
            let error = Cli::try_parse_from(
                ["batter-flags"]
                    .into_iter()
                    .chain(args.iter().copied())
                    .chain([flag]),
            )
            .unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
            error
                .to_string()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        let root = help(&[]);
        assert!(
            root.contains("--timeout") && root.contains("end-to-end timeout in seconds, 1 to 60")
        );
        assert!(root.contains("--output") && root.contains("json"));
        let show = help(&["show"]);
        assert!(show.contains("revision_guard") && show.contains("--if-revision"));
        let history = help(&["history"]);
        assert!(history.contains("--after") && history.contains("starts from the first event"));
        let list = help(&["list"]);
        assert!(list.contains("--orphaned") && list.contains("no process row references"));
        let fleet = help(&["fleet"]);
        assert!(
            fleet.contains("--write")
                && fleet.contains("VERSION/UUID from a write report or audit history")
                && fleet.contains("Later confirmed versions count")
        );
        for (command, policy) in [
            (
                "set",
                &[
                    "new cross-flag holds",
                    "a continuing hold on this flag or unjudged catalogs",
                    "A held flag serves its declared base",
                ][..],
            ),
            (
                "kill",
                &[
                    "Has no effect on kill",
                    "can cause new holds without this option",
                ],
            ),
            (
                "archive",
                &[
                    "Has no effect on archive. Archiving skips the coordinated flip check",
                    "Has no effect on archive. Archiving skips invariant checks",
                ],
            ),
            (
                "restore",
                &[
                    "a continuing hold on the restored flag or unjudged catalogs",
                    "Restored switches can cause holds without this option",
                ],
            ),
        ] {
            let write = help(&[command]);
            for guidance in [
                "--if-revision",
                "revision_guard from show",
                "0 for an absent key or VERSION/UUID",
                "--accept-rolling-flip",
                "--accept-invariant-hold",
                "--yes",
            ]
            .into_iter()
            .chain(policy.iter().copied())
            {
                assert!(write.contains(guidance), "{command} {flag} lost {guidance}");
            }
            assert_eq!(
                write.contains("poll-by-poll rollout"),
                command != "archive",
                "{command} {flag}"
            );
        }
    }
}

#[test]
fn both_acceptance_options_still_parse_for_every_write() {
    for command in [
        &["set", "mode", "on"][..],
        &["kill", "halt", "engage"],
        &["archive", "mode"],
        &["restore", "mode"],
    ] {
        let cli = Cli::try_parse_from(
            ["batter-flags"]
                .into_iter()
                .chain(command.iter().copied())
                .chain([
                    "--actor",
                    "operator",
                    "--reason",
                    "rollout",
                    "--yes",
                    "--accept-invariant-hold",
                    "--accept-rolling-flip",
                ]),
        )
        .unwrap();
        assert!(plan::plan(cli.command).is_ok(), "{command:?}");
    }
}

#[test]
fn a_blocked_account_lookup_observes_deadlines_and_signals_before_connecting() {
    for name in ["options-deadline", "options-interrupt", "options-terminate"] {
        let run = ChildRun::run_with_policy(name, WaitPolicy::ExitAfter(Duration::from_secs(8)));
        run.validate(
            ExpectedExit::Code(1),
            &["options-started", "report-validated"],
            &["options-finished", "preflight-connected"],
        )
        .unwrap();
    }
}

#[test]
fn command_deadline_returns_its_report_and_exits_with_blocking_work_outstanding() {
    check("deadline");
}

#[test]
fn command_signals_return_their_report_and_exit_with_blocking_work_outstanding() {
    for name in ["interrupt", "terminate"] {
        check(name);
    }
}

#[test]
fn a_panicking_command_exits_with_blocking_work_outstanding() {
    for name in ["panic", "options-panic"] {
        let run = ChildRun::run_with_policy(name, WaitPolicy::ExitAfter(Duration::from_secs(8)));
        run.validate(
            ExpectedExit::Code(101),
            &[
                "blocking-started",
                "about-to-panic",
                "original-panic-resumed",
            ],
            &[
                "blocking-finished",
                "report-validated",
                "runtime-returned",
                "unexpected-panic",
            ],
        )
        .unwrap();
    }
}

fn check(name: &str) {
    let run = ChildRun::run_with_policy(name, WaitPolicy::ExitAfter(Duration::from_secs(8)));
    run.validate(
        ExpectedExit::Code(1),
        &[
            "blocking-started",
            "preflight-connected",
            "report-validated",
        ],
        &["blocking-finished"],
    )
    .unwrap();
}

pub(super) fn fixture() {
    let Some(name) = launch::scenario() else {
        return;
    };
    let scenario = match name.as_str() {
        "options-deadline" => Scenario::Options(End::Deadline),
        "options-interrupt" => Scenario::Options(End::Signal("-INT")),
        "options-terminate" => Scenario::Options(End::Signal("-TERM")),
        "deadline" => Scenario::Preflight(End::Deadline),
        "interrupt" => Scenario::Preflight(End::Signal("-INT")),
        "terminate" => Scenario::Preflight(End::Signal("-TERM")),
        "panic" => Scenario::RuntimePanic,
        "options-panic" => Scenario::OptionsPanic,
        _ => unreachable!("unknown fixture"),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let plan = plan::plan(Command::Show {
        key: "value".into(),
    })
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = Endpoint::parse(&format!(
        "postgres://ops@{}/flags?sslmode=disable",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let end = match scenario {
        Scenario::Options(end) => {
            let (_hold, held) = mpsc::channel::<()>();
            let report = run_prepared(
                runtime,
                plan,
                move || {
                    event("options-started");
                    signal_if_requested(end);
                    let _ = held.recv();
                    event("options-finished");
                    endpoint.options()
                },
                end.timeout(),
            );
            listener.set_nonblocking(true).unwrap();
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            end.validate(report, "the timeout passed while preparing the connection");
        }
        Scenario::Preflight(end) => {
            hold_worker(&runtime);
            end
        }
        Scenario::RuntimePanic => {
            hold_worker(&runtime);
            panicking(|| on_runtime(runtime, async { trigger_panic() }))
        }
        Scenario::OptionsPanic => {
            hold_worker(&runtime);
            panicking(|| run_prepared(runtime, plan, || trigger_panic(), Duration::from_secs(60)))
        }
    };
    let (connected, connection) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        event("preflight-connected");
        signal_if_requested(end);
        connected.send(stream).unwrap();
    });
    let report = run_prepared(runtime, plan, move || endpoint.options(), end.timeout());
    server.join().unwrap();
    let _stream = connection.recv_timeout(Duration::from_secs(2)).unwrap();
    end.validate(report, "the timeout passed before COMMIT; nothing written");
}

fn hold_worker(runtime: &tokio::runtime::Runtime) {
    let (started, running) = mpsc::channel();
    let (hold, held) = mpsc::channel::<()>();
    runtime.spawn_blocking(move || {
        event("blocking-started");
        started.send(()).unwrap();
        let _ = held.recv();
        event("blocking-finished");
    });
    running.recv_timeout(Duration::from_secs(2)).unwrap();
    // The isolated child's worker must remain blocked even through panic unwinding.
    std::mem::forget(hold);
}

fn signal_if_requested(end: End) {
    if let End::Signal(signal) = end {
        assert!(
            std::process::Command::new("kill")
                .args([signal, &std::process::id().to_string()])
                .status()
                .unwrap()
                .success()
        );
    }
}

impl End {
    fn timeout(self) -> Duration {
        match self {
            Self::Deadline => Duration::from_secs(1),
            Self::Signal(_) => Duration::from_secs(60),
        }
    }

    fn validate(self, report: Report, timeout_message: &str) -> ! {
        let rendered = report.render(Output::Json);
        let json: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(json["command"], "show");
        assert_eq!(json["exit"], 1);
        match self {
            Self::Deadline => {
                assert_eq!(json["outcome"], "failed");
                assert_eq!(json["message"], timeout_message);
            }
            Self::Signal(_) => assert_eq!(json["outcome"], "interrupted"),
        }
        println!("{rendered}");
        event("report-validated");
        // Keep the blocking task held through exit, exactly the root's boundary.
        std::process::exit(i32::from(report.exit));
    }
}

fn trigger_panic() -> ! {
    event("about-to-panic");
    panic!("fixed fixture panic");
}

fn panicking(work: impl FnOnce() -> Report) -> ! {
    // The watchdog rejects panic output even for exit 101. Suppress the hook only in the
    // isolated child.
    std::panic::set_hook(Box::new(|_| {}));
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
    match outcome {
        Err(payload) if payload.downcast_ref::<&str>() == Some(&"fixed fixture panic") => {
            event("original-panic-resumed");
            std::panic::resume_unwind(payload);
        }
        Err(_) => {
            event("unexpected-panic");
            std::process::exit(2);
        }
        Ok(_) => {
            event("runtime-returned");
            std::process::exit(1);
        }
    }
}

fn event(name: &str) {
    let mut output = std::io::stdout().lock();
    writeln!(output, "\nbatter-fixture:{name}").unwrap();
    output.flush().unwrap();
}
