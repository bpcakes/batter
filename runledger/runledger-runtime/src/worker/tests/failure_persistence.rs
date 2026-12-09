use super::*;

#[tokio::test]
async fn worker_persists_timeout_and_lease_expired_as_distinct_attempt_outcomes() {
    for (failure, expected_outcome) in [
        (JobFailure::timeout("test.timeout", "timed out"), "TIMEOUT"),
        (
            JobFailure::lease_expired("test.lease_expired", "handler reported lease expiry"),
            "LEASE_EXPIRED",
        ),
    ] {
        let observation = observe_retry_delay_override_failure(
            "worker_attempt_kind",
            "jobs.test.attempt_kind",
            |_| failure,
            3,
            None,
        )
        .await;

        assert_eq!(
            observation.attempt_outcome.as_deref(),
            Some(expected_outcome)
        );
        assert_eq!(observation.status, JobStatus::Pending);
        assert_eq!(observation.retry_event_count, 1);
    }
}

#[tokio::test]
async fn worker_dead_letters_an_oversized_handler_retry_delay_with_attempts_remaining() {
    let observation = observe_retry_delay_override_failure(
        "worker_oversized_delay",
        "jobs.test.oversized_delay",
        |_| {
            JobFailure::retryable("test.retry_later", "provider requested a retry")
                .retry_not_before_delay(Duration::from_millis(i32::MAX as u64 + 1))
        },
        3,
        None,
    )
    .await;

    assert_eq!(observation.runs, 1);
    assert_eq!(observation.status, JobStatus::DeadLettered);
    assert_eq!(observation.attempt_outcome.as_deref(), Some("TERMINAL"));
    assert_eq!(
        observation.failed_event_error_code.as_deref(),
        Some("job.invalid_retry_timing")
    );
    assert_eq!(observation.attempt_retry_delay_ms, None);
    assert_eq!(observation.retry_event_count, 0);
}
