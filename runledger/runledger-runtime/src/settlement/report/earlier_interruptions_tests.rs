use super::*;
use std::num::NonZeroU64;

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
async fn clean_stop_earlier_interruptions_excludes_settlement_and_observation_failures() {
    assert_eq!(clean_report(0).clean_stop_earlier_interruptions(), None);
    assert_eq!(
        clean_report(3).clean_stop_earlier_interruptions(),
        NonZeroU64::new(3)
    );

    let unjoined = tokio::spawn(std::future::pending::<()>());
    let non_clean_cases = vec![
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

    for report in non_clean_cases {
        assert_eq!(report.clean_stop_earlier_interruptions(), None);
    }

    unjoined.abort();
    let _ = unjoined.await;
}

#[tokio::test]
async fn clean_stop_earlier_interruptions_excludes_callback_loop_and_descendant_failures() {
    let unjoined = tokio::spawn(std::future::pending::<()>());
    let panicked = Arc::new(
        tokio::spawn(async { panic!("private drain panic") })
            .await
            .expect_err("panic join error"),
    );

    let non_clean_cases = vec![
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
                result: Ok(RuntimeLoopExit::Completed),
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

    for report in non_clean_cases {
        assert_eq!(report.clean_stop_earlier_interruptions(), None);
    }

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
    assert_eq!(
        stopped.report().clean_stop_earlier_interruptions(),
        NonZeroU64::new(2)
    );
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
