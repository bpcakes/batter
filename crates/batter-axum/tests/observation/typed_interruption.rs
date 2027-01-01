use super::{BUDGET, Capture, elapse_in_poll, policy, receipt, request, responder};
use axum::{
    body::to_bytes,
    http::{Extensions, StatusCode},
    response::IntoResponse,
};
use batter_axum::{
    HttpFailure, RequestInterruptionResponder,
    low_level::{admit_nested_response, admit_response},
};
use batter_core::operation::Interruption;
use tokio::sync::mpsc;
use tracing::instrument::WithSubscriber;

#[derive(Clone, Copy)]
enum Transfer {
    Cloned,
    Moved,
}

fn discarded_render(responder: &RequestInterruptionResponder, transfer: Transfer) -> Extensions {
    let cancelled = responder.render(Interruption::Cancelled);
    match transfer {
        Transfer::Cloned => cancelled.extensions().clone(),
        Transfer::Moved => cancelled.into_parts().0.extensions,
    }
}

#[tokio::test(start_paused = true)]
async fn recycled_interruption_metadata_cannot_revoke_a_fresh_nested_receipt() {
    for transfer in [Transfer::Cloned, Transfer::Moved] {
        let mut foreign = None;
        admit_response(policy(BUDGET), request("POST", "/other"), |req| {
            foreign = Some(discarded_render(&responder(&req), transfer));
            async { StatusCode::NO_CONTENT.into_response().into() }
        })
        .await;
        for overlay in [foreign, None] {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let response =
                admit_response(policy(BUDGET), request("POST", "/work"), |req| async move {
                    let outer = responder(&req);
                    let registered = outer.observe_admission_response(move |answer| {
                        tx.send(answer.status()).unwrap();
                    });
                    assert!(registered.is_ok());
                    admit_nested_response(&outer, policy(BUDGET * 2), req, |req| async move {
                        let inner = responder(&req);
                        let metadata =
                            overlay.unwrap_or_else(|| discarded_render(&inner, transfer));
                        elapse_in_poll(BUDGET);
                        inner.acknowledge_response((metadata, receipt()).into_response())
                    })
                    .await
                })
                .await;
            assert_eq!(response.status(), StatusCode::CREATED);
            assert_eq!(rx.try_recv().unwrap(), response.status());
            assert!(rx.try_recv().is_err());
            assert_eq!(
                to_bytes(response.into_body(), 128).await.unwrap(),
                "receipt"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn typed_selection_and_telemetry_ignore_raw_interruption_metadata() {
    for confirmed in [false, true] {
        let capture = Capture::new();
        let response = admit_response(policy(BUDGET), request("POST", "/work"), |req| async move {
            let r = responder(&req);
            let fresh = (discarded_render(&r, Transfer::Cloned), receipt()).into_response();
            if confirmed {
                r.acknowledge_response(fresh)
            } else {
                elapse_in_poll(BUDGET);
                fresh.into()
            }
        })
        .with_subscriber(capture.dispatch.clone())
        .await;
        let (status, outcome) = if confirmed {
            (StatusCode::CREATED, "succeeded")
        } else {
            (HttpFailure::DeadlineExceeded.status(), "deadline_exceeded")
        };
        assert_eq!(response.status(), status);
        let text = capture.text();
        let operation = text
            .lines()
            .find(|line| line.contains("operation boundary finished"))
            .unwrap();
        assert!(
            operation.contains(&format!("outcome=\"{outcome}\"")),
            "{text}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn extracting_the_response_relinquishes_a_typed_interruption() {
    let policy = policy(BUDGET)
        .with_failure_renderer(|reason, _| (reason.status(), reason.code()).into_response());
    let response = admit_response(policy, request("POST", "/work"), |req| async move {
        let cancelled = responder(&req).render_admission_response(Interruption::Cancelled);
        elapse_in_poll(BUDGET);
        cancelled.into_unacknowledged().into()
    })
    .await;
    assert_eq!(
        to_bytes(response.into_body(), 128).await.unwrap(),
        "deadline_exceeded"
    );
}
