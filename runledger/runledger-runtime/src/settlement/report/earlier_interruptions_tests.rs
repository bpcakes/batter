use super::*;
use crate::settlement::callbacks::{MAX_PRIOR_PANIC_MESSAGE_BYTES, MAX_RECENT_PRIOR_RECORDS};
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
    assert!(
        stopped
            .report()
            .latest_prior_callback_interruption_at()
            .is_some()
    );
    assert!(matches!(
        stopped.report().callback_history(),
        RuntimeCallbackHistory::Exact {
            prior_count,
            truncated_during_stop: 0,
            ..
        } if prior_count.get() == 2
    ));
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

    let prior_at = tokio::time::Instant::now();
    registry.record_callback(RuntimeCallbackFailure::TimedOut {
        callback: "dead_letter_hook",
    });
    tokio::time::advance(Duration::from_secs(1)).await;

    let enclosing_started = tokio::time::Instant::now();
    registry.record_callback(RuntimeCallbackFailure::Panicked {
        callback: "job_handler",
        message: "same-poll panic".to_owned(),
    });
    let aborted_task = registry.spawn("terminal_observer", std::future::pending::<()>());
    aborted_task.abort();
    let _ = aborted_task.await;
    registry.collect_finished();

    shutdown.handle().request_since(enclosing_started);

    let (observations, pending) = registry.settlement_snapshot();
    assert!(pending.is_empty());
    assert_eq!(
        observations.history,
        RuntimeCallbackHistory::Exact {
            prior_count: std::num::NonZeroU64::MIN,
            latest_prior_at: prior_at,
            truncated_during_stop: 0,
        }
    );
    assert_eq!(observations.callback_failures.len(), 1);
    assert_eq!(observations.callback_failures[0].callback(), "job_handler");
    assert_eq!(observations.records.len(), 1);
    assert_eq!(observations.records[0].task, "terminal_observer");

    let report = RuntimeShutdownReport::from_observations(
        RuntimeShutdownCause::Requested,
        Vec::new(),
        observations,
        RuntimeShutdownSettlement::Settled,
        RuntimeShutdownObservations::default(),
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

#[tokio::test(start_paused = true)]
async fn ring_overflow_after_enclosing_stop_reports_truncation_without_claiming_prior_interruptions()
 {
    // 1. 65 callbacks after enclosing_started (0 before) -> 0 prior, 64 retained, 1 truncated.
    let (shutdown, _rx) = crate::shutdown::ShutdownSignal::channel();
    let registry = crate::settlement::TaskRegistry::supervised(shutdown.clone());
    let enclosing_started = tokio::time::Instant::now();
    for _ in 0..=MAX_RECENT_PRIOR_RECORDS {
        registry.record_callback(RuntimeCallbackFailure::TimedOut {
            callback: "job_handler",
        });
    }
    shutdown.handle().request_since(enclosing_started);
    let (observations, _) = registry.settlement_snapshot();
    let report = RuntimeShutdownReport::from_observations(
        RuntimeShutdownCause::Requested,
        Vec::new(),
        observations,
        RuntimeShutdownSettlement::Settled,
        RuntimeShutdownObservations::default(),
    );
    assert_eq!(report.prior_callback_interruptions(), 0);
    assert!(report.latest_prior_callback_interruption_at().is_none());
    assert_eq!(report.callback_failures().len(), MAX_RECENT_PRIOR_RECORDS);
    assert_eq!(
        report.callback_history(),
        RuntimeCallbackHistory::None {
            truncated_during_stop: 1,
        }
    );
    assert!(matches!(
        crate::low_level::classify_assuming_owned_callbacks(report),
        RuntimeSettlement::Unsettled(unsettled)
            if matches!(
                unsettled.failure(),
                RuntimeShutdownFailure::CallbackInterrupted { callback: "job_handler" }
            )
    ));

    // 2. 65 best-effort aborts after enclosing_started (0 before) -> 0 prior, 64 retained, 1 truncated.
    let (abort_shutdown, _rx) = crate::shutdown::ShutdownSignal::channel();
    let abort_registry = crate::settlement::TaskRegistry::supervised(abort_shutdown.clone());
    let abort_started = tokio::time::Instant::now();
    for _ in 0..=MAX_RECENT_PRIOR_RECORDS {
        let task = abort_registry.spawn("terminal_observer", std::future::pending::<()>());
        task.abort();
        let _ = task.await;
    }
    abort_registry.collect_finished();
    abort_shutdown.handle().request_since(abort_started);
    let (abort_obs, _) = abort_registry.settlement_snapshot();
    let abort_report = RuntimeShutdownReport::from_observations(
        RuntimeShutdownCause::Requested,
        Vec::new(),
        abort_obs,
        RuntimeShutdownSettlement::Settled,
        RuntimeShutdownObservations::default(),
    );
    assert_eq!(abort_report.prior_callback_interruptions(), 0);
    assert_eq!(abort_report.descendants().len(), MAX_RECENT_PRIOR_RECORDS);
    assert_eq!(
        abort_report.callback_history(),
        RuntimeCallbackHistory::None {
            truncated_during_stop: 1,
        }
    );
    assert!(matches!(
        crate::low_level::classify_assuming_owned_callbacks(abort_report),
        RuntimeSettlement::Unsettled(unsettled)
            if matches!(
                unsettled.failure(),
                RuntimeShutdownFailure::DescendantJoin { task: "terminal_observer", .. }
            )
    ));
}

#[tokio::test(start_paused = true)]
async fn historical_ring_overflow_before_enclosing_stop_preserves_prior_count() {
    let (hist_shutdown, _rx) = crate::shutdown::ShutdownSignal::channel();
    let hist_registry = crate::settlement::TaskRegistry::supervised(hist_shutdown.clone());
    for _ in 0..(MAX_RECENT_PRIOR_RECORDS + 6) {
        hist_registry.record_callback(RuntimeCallbackFailure::TimedOut {
            callback: "dead_letter_hook",
        });
    }
    let expected_latest = tokio::time::Instant::now();
    tokio::time::advance(Duration::from_secs(1)).await;
    hist_shutdown
        .handle()
        .request_since(tokio::time::Instant::now());
    let (hist_obs, _) = hist_registry.settlement_snapshot();
    let hist_report = RuntimeShutdownReport::from_observations(
        RuntimeShutdownCause::Requested,
        vec![RuntimeLoopRecord {
            task: "worker",
            result: Ok(RuntimeLoopExit::Shutdown),
            abort_requested: false,
        }],
        hist_obs,
        RuntimeShutdownSettlement::Settled,
        RuntimeShutdownObservations::default(),
    );
    assert_eq!(
        hist_report.prior_callback_interruptions(),
        (MAX_RECENT_PRIOR_RECORDS + 6) as u64
    );
    assert_eq!(
        hist_report.latest_prior_callback_interruption_at(),
        Some(expected_latest)
    );
    assert_eq!(
        hist_report.callback_history(),
        RuntimeCallbackHistory::Exact {
            prior_count: std::num::NonZeroU64::new((MAX_RECENT_PRIOR_RECORDS + 6) as u64)
                .expect("nonzero test count"),
            latest_prior_at: expected_latest,
            truncated_during_stop: 0,
        }
    );
    assert!(matches!(
        crate::low_level::classify_assuming_owned_callbacks(hist_report),
        RuntimeSettlement::StoppedWithFailures(stopped)
            if matches!(
                stopped.failure(),
                RuntimeShutdownFailure::EarlierCallbackInterruptions { count }
                    if *count == (MAX_RECENT_PRIOR_RECORDS + 6) as u64
            )
    ));
}

#[tokio::test(start_paused = true)]
async fn two_entry_boundary_eviction_remains_exact() {
    let (two_shutdown, _rx) = crate::shutdown::ShutdownSignal::channel();
    let two_registry = crate::settlement::TaskRegistry::supervised(two_shutdown.clone());
    let sole_prior_at = tokio::time::Instant::now();
    two_registry.record_callback(RuntimeCallbackFailure::TimedOut {
        callback: "dead_letter_hook",
    });
    tokio::time::advance(Duration::from_secs(1)).await;
    let two_started = tokio::time::Instant::now();
    for _ in 0..=MAX_RECENT_PRIOR_RECORDS {
        two_registry.record_callback(RuntimeCallbackFailure::TimedOut {
            callback: "job_handler",
        });
    }
    two_shutdown.handle().request_since(two_started);
    let (two_obs, _) = two_registry.settlement_snapshot();
    let two_report = RuntimeShutdownReport::from_observations(
        RuntimeShutdownCause::Requested,
        Vec::new(),
        two_obs,
        RuntimeShutdownSettlement::Settled,
        RuntimeShutdownObservations::default(),
    );
    assert_eq!(
        two_report.callback_history(),
        RuntimeCallbackHistory::Exact {
            prior_count: std::num::NonZeroU64::MIN,
            latest_prior_at: sole_prior_at,
            truncated_during_stop: 1,
        }
    );
}

#[tokio::test(start_paused = true)]
async fn mixed_ring_eviction_across_stop_boundary_reports_uncertainty_bounds() {
    // 2 prior callbacks + 65 post-stop callbacks (evicting 3 records across the
    // stop timestamp), plus 1 exact prior abort -> 2..=3 prior, 1..=2 truncated.
    let (mixed_shutdown, _rx) = crate::shutdown::ShutdownSignal::channel();
    let mixed_registry = crate::settlement::TaskRegistry::supervised(mixed_shutdown.clone());
    mixed_registry.record_callback(RuntimeCallbackFailure::TimedOut {
        callback: "dead_letter_hook",
    });
    tokio::time::advance(Duration::from_secs(1)).await;
    mixed_registry.record_callback(RuntimeCallbackFailure::TimedOut {
        callback: "dead_letter_hook",
    });
    let abort_prior = mixed_registry.spawn("terminal_observer", std::future::pending::<()>());
    abort_prior.abort();
    let _ = abort_prior.await;
    mixed_registry.collect_finished();
    tokio::time::advance(Duration::from_secs(1)).await;
    let mixed_started = tokio::time::Instant::now();
    for _ in 0..=MAX_RECENT_PRIOR_RECORDS {
        mixed_registry.record_callback(RuntimeCallbackFailure::TimedOut {
            callback: "job_handler",
        });
    }
    mixed_shutdown.handle().request_since(mixed_started);
    let (mixed_obs, _) = mixed_registry.settlement_snapshot();
    let mixed_report = RuntimeShutdownReport::from_observations(
        RuntimeShutdownCause::Requested,
        Vec::new(),
        mixed_obs,
        RuntimeShutdownSettlement::Settled,
        RuntimeShutdownObservations::default(),
    );
    // Callback ring evicted 3 records (1..=2 prior, 1..=2 stop-time), plus 1 exact prior abort -> 2..=3 prior!
    assert_eq!(
        mixed_report.callback_history(),
        RuntimeCallbackHistory::UncertainBoundary {
            min_prior_count: std::num::NonZeroU64::new(2).expect("nonzero min prior"),
            max_prior_count: std::num::NonZeroU64::new(3).expect("nonzero max prior"),
            min_truncated_during_stop: std::num::NonZeroU64::MIN,
            max_truncated_during_stop: std::num::NonZeroU64::new(2).expect("nonzero max truncated"),
        }
    );
    assert_eq!(mixed_report.prior_callback_interruptions(), 2);
    assert!(
        mixed_report
            .latest_prior_callback_interruption_at()
            .is_none()
    );
    assert_eq!(
        mixed_report.callback_failures().len(),
        MAX_RECENT_PRIOR_RECORDS
    );
    assert!(matches!(
        crate::low_level::classify_assuming_owned_callbacks(mixed_report),
        RuntimeSettlement::Unsettled(_)
    ));
}

#[tokio::test(start_paused = true)]
async fn shutdown_request_state_tightens_clocks_monotonically_and_preserves_first_cause() {
    let (shutdown, _rx) = crate::shutdown::ShutdownSignal::channel();
    assert!(shutdown.requested_at().is_none());
    assert!(shutdown.enclosing_clock().started_at().is_none());

    let t1 = tokio::time::Instant::now();
    tokio::time::advance(Duration::from_secs(2)).await;
    let t2 = tokio::time::Instant::now();
    tokio::time::advance(Duration::from_secs(2)).await;
    let t3 = tokio::time::Instant::now();

    shutdown.request_with(RuntimeShutdownCause::LoopFailure("worker"));
    assert_eq!(shutdown.requested_at(), Some(t3));
    assert!(shutdown.enclosing_clock().started_at().is_none());

    assert_eq!(shutdown.handle().request_since(t2), t2);
    assert_eq!(shutdown.requested_at(), Some(t2));
    assert_eq!(shutdown.enclosing_clock().started_at(), Some(t2));

    assert_eq!(shutdown.handle().request_since(t3), t2);
    assert_eq!(shutdown.requested_at(), Some(t2));
    assert_eq!(shutdown.enclosing_clock().started_at(), Some(t2));

    assert_eq!(shutdown.handle().request_since(t1), t1);
    assert_eq!(shutdown.requested_at(), Some(t1));
    assert_eq!(shutdown.enclosing_clock().started_at(), Some(t1));
    assert_eq!(
        shutdown.cause(),
        RuntimeShutdownCause::LoopFailure("worker")
    );
}

#[tokio::test(start_paused = true)]
async fn oversized_prior_callback_panics_bound_retained_bytes_and_report_promoted_truncation() {
    let (shutdown, _rx) = crate::shutdown::ShutdownSignal::channel();
    let registry = crate::settlement::TaskRegistry::supervised(shutdown.clone());
    let earliest_at = tokio::time::Instant::now();
    // Place a 4-byte UTF-8 character across `MAX_PRIOR_PANIC_MESSAGE_BYTES` (bytes 1022..1026).
    let mut payload = "x".repeat(MAX_PRIOR_PANIC_MESSAGE_BYTES - 2);
    payload.push('\u{1f980}');
    payload.push_str(&"y".repeat(1_048_576 - payload.len()));
    let expected_kept = MAX_PRIOR_PANIC_MESSAGE_BYTES - 2;
    let expected_omitted_per_entry = (payload.len() - expected_kept) as u64;

    for _ in 0..MAX_RECENT_PRIOR_RECORDS {
        registry.record_callback(RuntimeCallbackFailure::Panicked {
            callback: "dead_letter_hook",
            message: payload.clone(),
        });
    }
    let latest_at = tokio::time::Instant::now();
    assert!(
        registry.prior_callback_retained_bytes()
            <= MAX_RECENT_PRIOR_RECORDS * MAX_PRIOR_PANIC_MESSAGE_BYTES
    );

    // 1. Historical stop after `latest_at`: messages stay unpromoted, omitted bytes = 0.
    tokio::time::advance(Duration::from_secs(1)).await;
    let after_all = tokio::time::Instant::now();
    shutdown.handle().request_since(after_all);
    let (hist_obs, _) = registry.settlement_snapshot();
    let hist_report = RuntimeShutdownReport::from_observations(
        RuntimeShutdownCause::Requested,
        Vec::new(),
        hist_obs,
        RuntimeShutdownSettlement::Settled,
        RuntimeShutdownObservations::default(),
    );
    assert_eq!(
        hist_report.prior_callback_interruptions(),
        MAX_RECENT_PRIOR_RECORDS as u64
    );
    assert_eq!(
        hist_report.latest_prior_callback_interruption_at(),
        Some(latest_at)
    );
    assert_eq!(hist_report.truncated_callback_panic_bytes(), 0);

    // 2. Enclosing stop at `earliest_at`: all 64 promote with bounded UTF-8 messages and exact omitted byte total.
    shutdown.handle().request_since(earliest_at);
    let (prom_obs, _) = registry.settlement_snapshot();
    let prom_report = RuntimeShutdownReport::from_observations(
        RuntimeShutdownCause::Requested,
        Vec::new(),
        prom_obs,
        RuntimeShutdownSettlement::Settled,
        RuntimeShutdownObservations::default(),
    );
    assert_eq!(
        prom_report.callback_failures().len(),
        MAX_RECENT_PRIOR_RECORDS
    );
    assert_eq!(
        prom_report.truncated_callback_panic_bytes(),
        expected_omitted_per_entry * (MAX_RECENT_PRIOR_RECORDS as u64)
    );
    assert!(prom_report.callback_failures().iter().all(|entry| matches!(
        entry,
        RuntimeCallbackFailure::Panicked { message, .. } if message.len() == expected_kept
    )));
}

#[tokio::test]
async fn concurrent_callback_recording_and_stop_request_serialize_stopping_phase() {
    use std::sync::{Arc, Barrier};

    for _ in 0..256 {
        let (shutdown, _rx) = crate::shutdown::ShutdownSignal::channel();
        let registry = crate::settlement::TaskRegistry::supervised(shutdown.clone());
        let barrier = Arc::new(Barrier::new(3));

        let cb1_reg = registry.clone();
        let cb1_bar = Arc::clone(&barrier);
        let t1 = std::thread::spawn(move || {
            cb1_bar.wait();
            cb1_reg.record_callback(RuntimeCallbackFailure::TimedOut {
                callback: "dead_letter_hook",
            });
        });

        let cb2_reg = registry.clone();
        let cb2_bar = Arc::clone(&barrier);
        let t2 = std::thread::spawn(move || {
            cb2_bar.wait();
            cb2_reg.record_callback(RuntimeCallbackFailure::TimedOut {
                callback: "dead_letter_hook",
            });
        });

        barrier.wait();
        shutdown.request();
        t1.join().expect("callback thread 1");
        t2.join().expect("callback thread 2");

        let requested_at = shutdown.requested_at().expect("shutdown requested");
        let (during_stop, prior_count) = registry.callback_snapshot();
        assert_eq!(during_stop.len() as u64 + prior_count, 2);
        let (observations, _) = registry.settlement_snapshot();
        if let Some(latest_prior) = observations.history.exact_latest_prior_at() {
            assert!(latest_prior <= requested_at);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn registry_snapshot_reads_the_clock_after_harvesting_its_last_join() {
    #[derive(Clone)]
    struct ForwardOnHarvest(crate::shutdown::ShutdownHandle, Instant);
    impl Drop for ForwardOnHarvest {
        fn drop(&mut self) {
            self.0.request_since(self.1);
        }
    }

    let (shutdown, _) = crate::shutdown::ShutdownSignal::channel();
    let registry = crate::settlement::TaskRegistry::supervised(shutdown.clone());
    let boundary = Instant::now();
    registry.record_callback(RuntimeCallbackFailure::TimedOut {
        callback: "handler",
    });
    let clock = ForwardOnHarvest(shutdown.handle(), boundary);
    let task = registry.spawn("clock_source", async move { clock });
    while !task.is_finished() {
        tokio::task::yield_now().await;
    }
    drop(task);
    let (observed, pending) = registry.settlement_snapshot();
    assert!(pending.is_empty());
    assert_eq!(shutdown.enclosing_clock().started_at(), Some(boundary));
    assert_eq!(observed.history, RuntimeCallbackHistory::default());
    assert_eq!(observed.callback_failures[0].callback(), "handler");
}
