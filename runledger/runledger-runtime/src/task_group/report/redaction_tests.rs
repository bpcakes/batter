use super::record_result;
use crate::shutdown::ShutdownSignal;
use crate::test_logs::{LogBuffer, classified_join_errors};

#[tokio::test]
async fn supervised_loop_join_logs_identity_without_payloads() {
    for error in classified_join_errors().await {
        let log = LogBuffer::default();
        let _capture = tracing::dispatcher::set_default(&log.dispatch(tracing::Level::DEBUG));
        let (shutdown, _) = ShutdownSignal::channel();
        let mut records = Vec::new();
        record_result("scheduler", Err(error), false, &mut records, &shutdown);
        let error = records[0]
            .result
            .as_ref()
            .expect_err("join evidence remains retained");
        log.assert_join_error("supervised runtime loop join failed", error);
    }
}
