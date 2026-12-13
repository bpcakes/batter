use super::*;
use crate::test_logs::{LogBuffer, SentinelPayload, capture_logs, classified_join_errors};

fn job() -> JobObserverLogContext {
    JobObserverLogContext {
        job_id: Uuid::nil(),
        job_type: "jobs.test.worker.observer.redaction".to_owned(),
        run_number: 1,
        attempt: 1,
    }
}

async fn panicked_task_set(payload: SentinelPayload) -> (TaskSet<()>, tokio::task::Id) {
    let mut tasks = TaskSet::new();
    let task = tasks.spawn(async move { payload.raise() });
    while !task.is_finished() {
        tokio::task::yield_now().await;
    }
    (tasks, task.id())
}

#[tokio::test]
async fn running_notification_join_logs_omit_the_payload() {
    for error in classified_join_errors().await {
        let log = LogBuffer::default();
        let _capture = capture_logs(&log);
        log_running_notification_join_error(&job(), &error);
        let message = if error.is_cancelled() {
            "job running observer task was cancelled; continuing worker job task"
        } else {
            "job running observer task panicked; continuing worker job task"
        };
        log.assert_join_error(message, &error);
    }
}

#[tokio::test]
async fn observer_task_set_join_logs_omit_the_payload() {
    for payload in SentinelPayload::ALL {
        let (mut tasks, task_id) = panicked_task_set(payload).await;
        let log = LogBuffer::default();
        let capture = capture_logs(&log);
        drain_finished_terminal_observer_tasks(&mut tasks);
        log.assert_join_fields("terminal observer task crashed", task_id, true, false);
        drop(capture);

        let (mut tasks, task_id) = panicked_task_set(payload).await;
        let log = LogBuffer::default();
        let capture = capture_logs(&log);
        drain_terminal_observer_tasks(&mut tasks).await;
        log.assert_join_fields(
            "terminal observer task crashed while draining worker shutdown",
            task_id,
            true,
            false,
        );
        drop(capture);

        let (mut tasks, task_id) = panicked_task_set(payload).await;
        let log = LogBuffer::default();
        let capture = capture_logs(&log);
        assert_eq!(drain_aborted_terminal_observer_tasks(&mut tasks).await, 0);
        log.assert_join_fields(
            "terminal observer task failed after worker shutdown abort",
            task_id,
            true,
            false,
        );
        drop(capture);
    }
}
