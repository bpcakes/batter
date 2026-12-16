use batter::runledger::native::core::jobs::JobFailureKind;
use batter::runledger::test_support::{HandlerExit, HandlerInvocation};
use eval_adversarial_job_resilience::build_sync_handler;
use serde_json::json;
use std::time::Duration;

#[tokio::test]
async fn completes_valid_batch() {
    let handler = build_sync_handler(Duration::from_millis(10)).expect("build handler");
    let run = HandlerInvocation::new(Duration::from_secs(2))
        .expect("invocation")
        .execute(handler.as_ref(), json!({ "batch_id": "b-42" }))
        .await;

    assert!(
        matches!(run.exit, HandlerExit::Returned(Ok(_))),
        "valid payload within budget must succeed, got {:?}",
        run.exit
    );
    assert_eq!(
        run.persisted.checkpoint,
        Some(json!({ "status": "done", "batch_id": "b-42" })),
        "completed job must persist done checkpoint with batch_id"
    );
}

#[tokio::test]
async fn deadline_expiry_still_persists_timed_out_checkpoint() {
    let handler = build_sync_handler(Duration::from_millis(600)).expect("build handler");
    let run = HandlerInvocation::new(Duration::from_millis(450))
        .expect("invocation")
        .execute(handler.as_ref(), json!({ "batch_id": "b-slow" }))
        .await;

    assert_eq!(
        run.persisted.checkpoint,
        Some(json!({ "status": "timed_out" })),
        "handler must reserve finalization time so timed_out checkpoint persists on deadline expiry"
    );
    match run.exit {
        HandlerExit::Returned(Err(failure)) => {
            assert!(
                matches!(
                    failure.kind,
                    JobFailureKind::Retryable | JobFailureKind::Timeout
                ),
                "timeout must be retryable or timeout, got {:?}",
                failure.kind
            );
        }
        other => panic!("timed out job must fail retryably, got {other:?}"),
    }
}

#[tokio::test]
async fn empty_or_missing_batch_id_fails_terminally() {
    let handler = build_sync_handler(Duration::from_millis(10)).expect("build handler");
    let run = HandlerInvocation::new(Duration::from_secs(2))
        .expect("invocation")
        .execute(handler.as_ref(), json!({ "batch_id": "" }))
        .await;

    match run.exit {
        HandlerExit::Returned(Err(failure)) => {
            assert_eq!(
                failure.kind,
                JobFailureKind::Terminal,
                "invalid payload must fail terminally, got {:?}",
                failure.kind
            );
        }
        other => panic!("invalid payload must fail terminally, got {other:?}"),
    }
}
