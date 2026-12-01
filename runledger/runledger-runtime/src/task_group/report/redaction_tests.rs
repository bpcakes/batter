use super::record_result;
use crate::shutdown::ShutdownSignal;
use crate::test_logs::{LogBuffer, SentinelPayload, panicked_join_error};

const CHILD_FIXTURE: &str = "task_group::report::redaction_tests::join_log_child_fixture";

#[test]
fn supervised_loop_join_logs_identity_without_payloads() {
    // Isolate the callsite's first registration under this test's subscriber.
    crate::test_subprocess::run_case(CHILD_FIXTURE, "join");
}

#[tokio::test]
async fn join_log_child_fixture() {
    let Some(case) = crate::test_subprocess::child_scenario(CHILD_FIXTURE) else {
        return;
    };
    assert_eq!(case, "join");
    let mut errors = Vec::new();
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    for payload in SentinelPayload::ALL {
        errors.push(panicked_join_error(payload).await);
    }
    std::panic::set_hook(hook);
    let cancelled = tokio::spawn(std::future::pending::<()>());
    cancelled.abort();
    errors.push(cancelled.await.expect_err("task was aborted"));

    for error in errors {
        let expected = [
            format!("task_id={}", error.id()),
            format!("is_cancelled={}", error.is_cancelled()),
            format!("is_panic={}", error.is_panic()),
        ];
        let log = LogBuffer::default();
        let writer = log.clone();
        let _capture = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(tracing::Level::DEBUG)
                .with_writer(move || writer.clone())
                .finish(),
        );
        let (shutdown, _) = ShutdownSignal::channel();
        let mut records = Vec::new();
        record_result("scheduler", Err(error), false, &mut records, &shutdown);
        let message = "supervised runtime loop join failed";
        log.assert_redacted_event(message);
        let text = log.text();
        let event = text
            .lines()
            .find(|line| line.contains(message))
            .expect("join event");
        for field in expected {
            assert!(
                event.split_whitespace().any(|part| part == field),
                "{event}"
            );
        }
        assert!(records[0].result.is_err(), "join evidence remains retained");
    }
    crate::test_subprocess::completed();
}
