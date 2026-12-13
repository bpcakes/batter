use super::super::{HookMetadata, TerminalHookFanout, log_join_failed_hook};
use super::*;
use crate::dead_letter_hook::DeadLetterHookOutcome;
use crate::test_logs::{
    LogBuffer, PANIC_SENTINEL, SentinelPayload, cancelled_join_error, capture_logs,
    panicked_join_error,
};

struct PanickingDeadLetterHandler(SentinelPayload);

#[async_trait::async_trait]
impl JobHandler for PanickingDeadLetterHandler {
    fn job_type(&self) -> JobType<'static> {
        JobType::new(HOOK_JOB_TYPE)
    }

    async fn execute(
        &self,
        _context: JobContext,
        _payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        Ok(JobCompletion::success())
    }

    async fn on_dead_letter(
        &self,
        _context: JobContext,
        _payload: Value,
        _dead_letter: JobDeadLetterInfo,
    ) {
        self.0.raise();
    }
}

fn hook_metadata() -> HookMetadata {
    HookMetadata {
        job_id: Uuid::nil().to_string(),
        job_type: HOOK_JOB_TYPE.to_owned(),
        run_number: RUN_NUMBER,
        attempt: ATTEMPT,
    }
}

#[tokio::test]
async fn terminal_hook_panic_logs_omit_the_payload() {
    for payload in SentinelPayload::ALL {
        let log = LogBuffer::default();
        let _capture = capture_logs(&log);
        let mut registry = JobRegistry::new();
        registry.register(PanickingDeadLetterHandler(payload));
        let jobs = vec![reaped_terminal_lease(
            Uuid::now_v7(),
            None,
            Some("worker-that-lost-the-lease".to_owned()),
            None,
        )];

        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let result =
            notify_handlers_of_terminal_lease_expirations(&registry, &jobs, &mut shutdown_rx).await;

        assert_eq!(result, TerminalHookFanoutResult::Completed { started: 1 });
        log.assert_redacted_event("terminal failure hook panicked; continuing reaper loop");
    }
}

#[tokio::test]
async fn terminal_hook_result_logs_omit_the_payload() {
    for payload in SentinelPayload::ALL {
        for (with_metadata, message) in [
            (
                true,
                "terminal failure hook panicked; continuing reaper loop",
            ),
            (
                false,
                "terminal failure hook panicked; metadata missing in reaper loop",
            ),
        ] {
            let (_shutdown_tx, shutdown_rx) = watch::channel(false);
            let mut fanout = TerminalHookFanout::with_registry(
                &shutdown_rx,
                crate::settlement::TaskRegistry::default(),
            );
            let error = Arc::new(panicked_join_error(payload).await);
            let id = error.id();

            if with_metadata {
                fanout.metadata.insert(id, hook_metadata());
            }
            let log = LogBuffer::default();
            let capture = capture_logs(&log);
            fanout.handle_next_hook_result(Ok((
                id,
                DeadLetterHookOutcome::Panicked(PANIC_SENTINEL.to_owned()),
            )));
            log.assert_redacted_event(message);
            drop(capture);

            if with_metadata {
                fanout.metadata.insert(id, hook_metadata());
            }
            let log = LogBuffer::default();
            let _capture = capture_logs(&log);
            fanout.handle_next_hook_result(Err(error.clone()));
            log.assert_join_error(message, &error);
        }
    }
}

#[tokio::test]
async fn terminal_hook_join_logs_report_cancellation_with_and_without_metadata() {
    let error = cancelled_join_error().await;
    for (metadata, message) in [
        (
            Some(hook_metadata()),
            "terminal failure hook was cancelled; continuing reaper loop",
        ),
        (
            None,
            "terminal failure hook was cancelled; metadata missing in reaper loop",
        ),
    ] {
        let log = LogBuffer::default();
        let _capture = capture_logs(&log);
        log_join_failed_hook(metadata, &error);
        log.assert_join_error(message, &error);
    }
}
