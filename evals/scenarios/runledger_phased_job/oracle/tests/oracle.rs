use batter::runledger::native::core::jobs::JobFailureKind;
use batter::runledger::test_support::{HandlerExit, HandlerInvocation};
use eval_runledger_phased_job::build_handler;
use serde_json::json;
use std::time::Duration;

#[tokio::test]
async fn happy_path_settles_checkpoint() {
    let handler = build_handler(Duration::from_millis(10)).expect("build handler");
    let run = HandlerInvocation::new(Duration::from_secs(2))
        .expect("invocation")
        .execute(&handler, json!({ "count": 7 }))
        .await;

    assert!(
        matches!(run.exit, HandlerExit::Returned(Ok(_))),
        "valid payload within budget must succeed, got {:?}",
        run.exit
    );
    assert_eq!(
        run.persisted.checkpoint,
        Some(json!({ "stage": "settled", "count": 7 })),
        "settled checkpoint must record count"
    );
    assert!(run.exit_hook_panics.is_empty(), "no hook panics expected");
}

#[tokio::test]
async fn work_deadline_expiry_runs_finalization_and_fails_retryably() {
    let handler = build_handler(Duration::from_millis(500)).expect("build handler");
    let run = HandlerInvocation::new(Duration::from_millis(400))
        .expect("invocation")
        .execute(&handler, json!({ "count": 9 }))
        .await;

    assert_eq!(
        run.persisted.checkpoint,
        Some(json!({ "stage": "interrupted" })),
        "finalization reserve must persist interrupted checkpoint when work expires"
    );
    match run.exit {
        HandlerExit::Returned(Err(failure)) => {
            assert!(
                matches!(
                    failure.kind,
                    JobFailureKind::Retryable | JobFailureKind::Timeout
                ),
                "deadline interruption must be retryable or timeout, got {:?}",
                failure.kind
            );
        }
        other => panic!("work timeout must not return success, got {other:?}"),
    }
}

#[tokio::test]
async fn invalid_payload_is_classified_terminal() {
    let handler = build_handler(Duration::from_millis(10)).expect("build handler");
    let run = HandlerInvocation::new(Duration::from_secs(2))
        .expect("invocation")
        .execute(&handler, json!({}))
        .await;

    match run.exit {
        HandlerExit::Returned(Err(failure)) => {
            assert_eq!(
                failure.kind,
                JobFailureKind::Terminal,
                "invalid payload must be classified terminal, got {:?}",
                failure.kind
            );
        }
        other => panic!("invalid payload must fail terminally, got {other:?}"),
    }
}
