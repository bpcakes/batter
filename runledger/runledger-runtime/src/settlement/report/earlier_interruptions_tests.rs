use super::*;
use std::time::Duration;

fn clean_report(prior_callback_interruptions: u64) -> RuntimeShutdownReport {
    RuntimeShutdownReport::new(
        RuntimeShutdownCause::Requested,
        vec![RuntimeLoopRecord {
            task: "worker",
            result: Ok(RuntimeLoopExit::Shutdown),
            abort_requested: false,
        }],
        Vec::new(),
        RuntimeShutdownSettlement::Settled,
        RuntimeShutdownObservations::default(),
        Vec::new(),
        prior_callback_interruptions,
    )
}

#[tokio::test]
async fn failure_prioritizes_settlement_and_observation_errors_over_prior_interruptions() {
    assert!(clean_report(0).failure().is_none());
    assert!(matches!(
        clean_report(3).failure(),
        Some(RuntimeShutdownFailure::EarlierCallbackInterruptions { count: 3 })
    ));

    let unjoined = tokio::spawn(std::future::pending::<()>());
    let unsettled_cases = vec![
        RuntimeShutdownReport::new(
            RuntimeShutdownCause::Requested,
            Vec::new(),
            Vec::new(),
            RuntimeShutdownSettlement::AbortTimeout {
                unjoined: UnjoinedRuntimeTasks::new(vec![UnsettledRuntimeTask {
                    task: "worker_job",
                    id: unjoined.id(),
                    abort_requested: true,
                }])
                .expect("nonempty unjoined tasks"),
            },
            RuntimeShutdownObservations::default(),
            Vec::new(),
            2,
        ),
        RuntimeShutdownReport::new(
            RuntimeShutdownCause::Requested,
            Vec::new(),
            Vec::new(),
            RuntimeShutdownSettlement::Interrupted {
                unjoined: Vec::new(),
            },
            RuntimeShutdownObservations::default(),
            Vec::new(),
            2,
        ),
        RuntimeShutdownReport::new(
            RuntimeShutdownCause::Requested,
            Vec::new(),
            Vec::new(),
            RuntimeShutdownSettlement::Settled,
            RuntimeShutdownObservations {
                deadline_error: None,
                signal_error: None,
                signal_panic: Some(crate::RuntimeShutdownSignalPanic::Destruction {
                    message: "signal panic".to_owned(),
                }),
            },
            Vec::new(),
            2,
        ),
    ];

    for report in unsettled_cases {
        assert!(!matches!(
            report.failure(),
            None | Some(RuntimeShutdownFailure::EarlierCallbackInterruptions { .. })
        ));
        assert!(matches!(
            crate::low_level::classify_assuming_owned_callbacks(report),
            RuntimeSettlement::Unsettled(_)
        ));
    }

    let cooperative_failure_cases = vec![
        RuntimeShutdownReport::new(
            RuntimeShutdownCause::Requested,
            Vec::new(),
            Vec::new(),
            RuntimeShutdownSettlement::GracefulTimeout,
            RuntimeShutdownObservations::default(),
            Vec::new(),
            2,
        ),
        RuntimeShutdownReport::new(
            RuntimeShutdownCause::Requested,
            Vec::new(),
            Vec::new(),
            RuntimeShutdownSettlement::Settled,
            RuntimeShutdownObservations {
                deadline_error: Some(RuntimeError::ShutdownTimeoutTooLarge {
                    timeout: Duration::MAX,
                }),
                signal_error: None,
                signal_panic: None,
            },
            Vec::new(),
            2,
        ),
        RuntimeShutdownReport::new(
            RuntimeShutdownCause::SignalFailed,
            Vec::new(),
            Vec::new(),
            RuntimeShutdownSettlement::Settled,
            RuntimeShutdownObservations {
                deadline_error: None,
                signal_error: Some(crate::RuntimeShutdownSignalError::new(
                    std::io::Error::other("signal error"),
                )),
                signal_panic: None,
            },
            Vec::new(),
            2,
        ),
    ];

    for report in cooperative_failure_cases {
        let RuntimeSettlement::StoppedWithFailures(stopped) =
            crate::low_level::classify_assuming_owned_callbacks(report)
        else {
            panic!("joined non-interruption failure must classify as StoppedWithFailures");
        };
        assert!(!matches!(
            stopped.failure(),
            RuntimeShutdownFailure::EarlierCallbackInterruptions { .. }
        ));
    }

    unjoined.abort();
    let _ = unjoined.await;
}

#[tokio::test]
async fn failure_prioritizes_callback_loop_and_descendant_errors_over_prior_interruptions() {
    let unjoined = tokio::spawn(std::future::pending::<()>());
    let panicked = Arc::new(
        tokio::spawn(async { panic!("private drain panic") })
            .await
            .expect_err("panic join error"),
    );

    let unsettled_cases = vec![
        RuntimeShutdownReport::new(
            RuntimeShutdownCause::Requested,
            Vec::new(),
            Vec::new(),
            RuntimeShutdownSettlement::Settled,
            RuntimeShutdownObservations::default(),
            vec![RuntimeCallbackFailure::TimedOut {
                callback: "job_handler",
            }],
            2,
        ),
        RuntimeShutdownReport::new(
            RuntimeShutdownCause::Requested,
            vec![RuntimeLoopRecord {
                task: "worker",
                result: Err(Arc::clone(&panicked)),
                abort_requested: false,
            }],
            Vec::new(),
            RuntimeShutdownSettlement::Settled,
            RuntimeShutdownObservations::default(),
            Vec::new(),
            2,
        ),
        RuntimeShutdownReport::new(
            RuntimeShutdownCause::Requested,
            Vec::new(),
            vec![RuntimeTaskRecord {
                task: "terminal_observer",
                id: unjoined.id(),
                abort_requested: false,
                error: Some(Arc::clone(&panicked)),
                disposition: super::super::RuntimeTaskDisposition::Observed,
            }],
            RuntimeShutdownSettlement::Settled,
            RuntimeShutdownObservations::default(),
            Vec::new(),
            2,
        ),
    ];

    for report in unsettled_cases {
        assert!(!matches!(
            report.failure(),
            None | Some(RuntimeShutdownFailure::EarlierCallbackInterruptions { .. })
        ));
        assert!(matches!(
            crate::low_level::classify_assuming_owned_callbacks(report),
            RuntimeSettlement::Unsettled(_)
        ));
    }

    let unexpected_completion = RuntimeShutdownReport::new(
        RuntimeShutdownCause::Requested,
        vec![RuntimeLoopRecord {
            task: "worker",
            result: Ok(RuntimeLoopExit::Completed),
            abort_requested: false,
        }],
        Vec::new(),
        RuntimeShutdownSettlement::Settled,
        RuntimeShutdownObservations::default(),
        Vec::new(),
        2,
    );
    assert!(matches!(
        crate::low_level::classify_assuming_owned_callbacks(unexpected_completion),
        RuntimeSettlement::StoppedWithFailures(stopped)
            if matches!(
                stopped.failure(),
                RuntimeShutdownFailure::LoopExitedUnexpectedly { task: "worker" }
            )
    ));

    unjoined.abort();
    let _ = unjoined.await;
}

#[tokio::test]
async fn earlier_callback_interruptions_never_mask_a_drain_loop_or_signal_failure() {
    let panicked = Arc::new(
        tokio::spawn(async { panic!("private loop panic") })
            .await
            .expect_err("panic join error"),
    );
    let loop_panic = RuntimeShutdownReport::new(
        RuntimeShutdownCause::Requested,
        vec![RuntimeLoopRecord {
            task: "reaper",
            result: Err(Arc::clone(&panicked)),
            abort_requested: false,
        }],
        Vec::new(),
        RuntimeShutdownSettlement::Settled,
        RuntimeShutdownObservations::default(),
        Vec::new(),
        4,
    );
    assert!(matches!(
        loop_panic.failure(),
        Some(RuntimeShutdownFailure::LoopJoin { task: "reaper", .. })
    ));

    let signal_panic = RuntimeShutdownReport::new(
        RuntimeShutdownCause::Requested,
        Vec::new(),
        Vec::new(),
        RuntimeShutdownSettlement::Settled,
        RuntimeShutdownObservations {
            deadline_error: None,
            signal_error: None,
            signal_panic: Some(crate::RuntimeShutdownSignalPanic::Destruction {
                message: "private signal panic".to_owned(),
            }),
        },
        Vec::new(),
        4,
    );
    assert!(matches!(
        signal_panic.failure(),
        Some(RuntimeShutdownFailure::SignalPanicked)
    ));
}

#[tokio::test]
async fn classify_assuming_owned_callbacks_permits_cleanup_only_for_prior_interruptions() {
    assert!(matches!(
        crate::low_level::classify_assuming_owned_callbacks(clean_report(0)),
        RuntimeSettlement::Clean(_)
    ));

    let RuntimeSettlement::StoppedWithFailures(stopped) =
        crate::low_level::classify_assuming_owned_callbacks(clean_report(2))
    else {
        panic!("clean stop after earlier interruptions must yield StoppedWithFailures");
    };
    assert_eq!(stopped.report().prior_callback_interruptions(), 2);
    let (_permit, failure) = stopped.into_parts();
    assert!(matches!(
        failure,
        RuntimeShutdownFailure::EarlierCallbackInterruptions { count: 2 }
    ));

    let during_stop = RuntimeShutdownReport::new(
        RuntimeShutdownCause::Requested,
        Vec::new(),
        Vec::new(),
        RuntimeShutdownSettlement::Settled,
        RuntimeShutdownObservations::default(),
        vec![RuntimeCallbackFailure::TimedOut {
            callback: "job_handler",
        }],
        2,
    );
    assert!(matches!(
        crate::low_level::classify_assuming_owned_callbacks(during_stop),
        RuntimeSettlement::Unsettled(_)
    ));
}

#[tokio::test(start_paused = true)]
async fn enclosing_stop_clock_reclassifies_same_poll_callback_and_abort_out_of_prior_interruptions()
{
    let (shutdown, _rx) = crate::shutdown::ShutdownSignal::channel();
    let registry = crate::settlement::TaskRegistry::supervised(shutdown.clone());

    registry.record_callback(RuntimeCallbackFailure::TimedOut {
        callback: "dead_letter_hook",
    });
    tokio::time::advance(Duration::from_secs(1)).await;

    let enclosing_started = tokio::time::Instant::now();
    // Simulate a callback panicking and a best-effort task abort occurring after
    // the parent stop started, before the parent driver forwards `request_since`.
    registry.record_callback(RuntimeCallbackFailure::Panicked {
        callback: "job_handler",
        message: "same-poll panic".to_owned(),
    });
    let aborted_task = registry.spawn("terminal_observer", std::future::pending::<()>());
    aborted_task.abort();
    let _ = aborted_task.await;
    registry.collect_finished();

    shutdown.handle().request_since(enclosing_started);

    let (descendants, pending, callback_failures, prior) =
        registry.settlement_snapshot(shutdown.enclosing_requested_at());
    assert!(pending.is_empty());
    assert_eq!(prior, 1);
    assert_eq!(callback_failures.len(), 1);
    assert_eq!(callback_failures[0].callback(), "job_handler");
    assert_eq!(descendants.len(), 1);
    assert_eq!(descendants[0].task, "terminal_observer");

    let report = RuntimeShutdownReport::new(
        RuntimeShutdownCause::Requested,
        Vec::new(),
        descendants,
        RuntimeShutdownSettlement::Settled,
        RuntimeShutdownObservations::default(),
        callback_failures,
        prior,
    );
    assert!(matches!(
        crate::low_level::classify_assuming_owned_callbacks(report),
        RuntimeSettlement::Unsettled(unsettled)
            if matches!(
                unsettled.failure(),
                RuntimeShutdownFailure::CallbackInterrupted { callback: "job_handler" }
            )
    ));
}
