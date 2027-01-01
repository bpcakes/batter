use super::{BUDGET, Capture, elapse_in_poll, policy, request};
use axum::{
    RequestExt,
    body::{Body, Bytes, HttpBody, to_bytes},
    extract::Request,
    http::{Extensions, StatusCode},
    response::{IntoResponse, Response},
    routing::MethodFilter,
};
use batter_axum::{
    AdmittedRequest, GuardedRouter, HttpBoundary, HttpFailure, RequestInterruptionResponder,
    RouteGroup,
    low_level::{admit_nested_response, admit_response},
};
use batter_core::operation::Interruption;
use http_body::Frame;
use std::{
    future::Future,
    pin::{Pin, pin},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
};
use tokio::sync::mpsc;
use tracing::instrument::WithSubscriber;

fn responder(req: &Request) -> RequestInterruptionResponder {
    req.extensions()
        .get::<RequestInterruptionResponder>()
        .unwrap()
        .clone()
}

fn receipt() -> Response {
    (StatusCode::CREATED, "receipt").into_response()
}

#[tokio::test(start_paused = true)]
async fn typed_routes_preserve_only_confirmed_ready_writes() {
    #[derive(Clone, Copy, Debug)]
    enum Finish {
        Confirmed,
        Ordinary,
        Pending,
        Rendered,
    }
    use Finish::*;
    for finish in [Confirmed, Ordinary, Pending, Rendered] {
        let capture = Capture::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let policy = policy(BUDGET).with_failure_renderer(|failure, _| {
            let status = match failure {
                HttpFailure::Cancelled => StatusCode::TOO_MANY_REQUESTS,
                _ => failure.status(),
            };
            (status, failure.code()).into_response()
        });
        let group = RouteGroup::new("writes", policy.clone(), GuardedRouter::new())
            .with_response_route("/work", MethodFilter::POST, move |mut req| async move {
                let admitted = req.extract_parts::<AdmittedRequest>().await.unwrap();
                let responder = admitted.interruption_responder();
                assert!(
                    responder
                        .observe_admission_response(move |answer| {
                            tx.send(answer.status()).unwrap();
                        })
                        .is_ok()
                );
                if matches!(finish, Pending) {
                    let _unused = responder.acknowledge_response(receipt());
                    std::future::pending::<()>().await;
                }
                elapse_in_poll(BUDGET);
                match finish {
                    Confirmed => responder.acknowledge_response(receipt()),
                    Ordinary | Pending => receipt().into(),
                    Rendered => {
                        let _discarded = responder.acknowledge_response(receipt());
                        responder.render_admission_response(Interruption::Cancelled)
                    }
                }
            });
        let client = HttpBoundary::new(policy)
            .with_group(group)
            .unwrap()
            .assemble(GuardedRouter::new())
            .await
            .unwrap()
            .in_process();
        let response = client
            .request(request("POST", "/work"))
            .with_subscriber(capture.dispatch.clone())
            .await;
        let (status, body, outcome) = match finish {
            Confirmed => (StatusCode::CREATED, "receipt", "succeeded"),
            Ordinary | Pending => (
                StatusCode::SERVICE_UNAVAILABLE,
                "deadline_exceeded",
                "deadline_exceeded",
            ),
            Rendered => (
                StatusCode::TOO_MANY_REQUESTS,
                "operation_cancelled",
                "cancelled",
            ),
        };
        assert_eq!(response.status(), status, "{finish:?}");
        assert_eq!(rx.try_recv().unwrap(), status, "{finish:?}");
        assert!(rx.try_recv().is_err());
        assert_eq!(to_bytes(response.into_body(), 128).await.unwrap(), body);
        let text = capture.text();
        let mut operations = text
            .lines()
            .filter(|line| line.contains("operation boundary finished"));
        assert!(
            operations
                .next()
                .unwrap()
                .contains(&format!("outcome=\"{outcome}\"")),
            "{text}"
        );
        assert!(operations.next().is_none(), "{text}");
    }
}

#[tokio::test(start_paused = true)]
async fn explicit_nesting_survives_extension_merges_but_new_requests_are_independent() {
    for nested in [true, false] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let response = admit_response(
            policy(BUDGET),
            request("POST", "/work"),
            |mut req| async move {
                let outer = responder(&req);
                let snapshot = req.extract_parts::<Extensions>().await.unwrap();
                if !nested {
                    req = request("POST", "/work");
                }
                req.extensions_mut().extend(snapshot);
                let handler = |req: Request| async move {
                    let inner = responder(&req);
                    assert!(
                        inner
                            .observe_admission_response(move |answer| {
                                tx.send(answer.status()).unwrap()
                            })
                            .is_ok()
                    );
                    elapse_in_poll(BUDGET);
                    inner.acknowledge_response(receipt())
                };
                if nested {
                    admit_nested_response(&outer, policy(BUDGET * 2), req, handler).await
                } else {
                    admit_response(policy(BUDGET * 2), req, handler)
                        .await
                        .into()
                }
            },
        )
        .await;
        assert_eq!(rx.try_recv().unwrap(), StatusCode::CREATED);
        assert!(rx.try_recv().is_err());
        if nested {
            assert_eq!(response.status(), StatusCode::CREATED);
            assert_eq!(
                to_bytes(response.into_body(), 128).await.unwrap(),
                "receipt"
            );
        } else {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn dropping_a_pending_nested_admission_keeps_outer_registration_open() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let response = admit_response(policy(BUDGET), request("POST", "/work"), |req| async move {
        let outer = responder(&req);
        {
            let mut nested = pin!(admit_nested_response(&outer, policy(BUDGET), req, |_| {
                std::future::pending()
            }));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(nested.as_mut().poll(&mut cx).is_pending());
        }
        let registration = outer.observe_admission_response(move |answer| {
            tx.send(answer.status()).unwrap();
        });
        assert!(registration.is_ok());
        receipt().into()
    })
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(rx.try_recv().unwrap(), response.status());
    assert!(rx.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn nested_interruption_consumes_the_decision_and_the_outer_observer_sees_replacement() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let response = admit_response(policy(BUDGET), request("POST", "/work"), |req| async move {
        let inner = policy(BUDGET * 2).with_failure_renderer(|reason, _| {
            assert_eq!(reason, HttpFailure::Cancelled);
            StatusCode::TOO_MANY_REQUESTS.into_response()
        });
        admit_nested_response(&responder(&req), inner, req, |req| async move {
            let inner = responder(&req);
            assert!(
                inner
                    .observe_admission_response(move |answer| tx.send(answer.status()).unwrap())
                    .is_ok()
            );
            elapse_in_poll(BUDGET);
            inner.render_admission_response(Interruption::Cancelled)
        })
        .await
    })
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(rx.try_recv().unwrap(), response.status());
    assert!(rx.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn another_request_cannot_spend_an_owned_decision() {
    for interrupted in [false, true] {
        let mut saved = None;
        admit_response(policy(BUDGET), request("POST", "/work"), |req| {
            let r = responder(&req);
            saved = Some(if interrupted {
                r.render_admission_response(Interruption::Cancelled)
            } else {
                r.acknowledge_response(receipt())
            });
            async { StatusCode::NO_CONTENT.into_response().into() }
        })
        .await;
        let response = admit_response(policy(BUDGET), request("POST", "/work"), |_| async {
            elapse_in_poll(BUDGET);
            saved.unwrap()
        })
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        assert!(
            std::str::from_utf8(&body)
                .unwrap()
                .contains("deadline_exceeded")
        );
    }
}

struct Replacement {
    retained: Body,
    fresh: Body,
    queried: Arc<AtomicBool>,
}

impl HttpBody for Replacement {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        Pin::new(&mut self.fresh).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.queried.store(true, Ordering::SeqCst);
        let _ = self.retained.is_end_stream();
        self.fresh.is_end_stream()
    }
}

#[tokio::test(start_paused = true)]
async fn replacing_a_body_loses_acknowledgement_without_probing_the_replacement() {
    let queried = Arc::new(AtomicBool::new(false));
    let flag = queried.clone();
    let response = admit_response(policy(BUDGET), request("POST", "/work"), |req| async move {
        let receipt = responder(&req).acknowledge_response(receipt());
        let mut response = receipt.into_unacknowledged().map(|retained| {
            Body::new(Replacement {
                retained,
                fresh: Body::from("other"),
                queried: flag,
            })
        });
        *response.status_mut() = StatusCode::OK;
        elapse_in_poll(BUDGET);
        response.into()
    })
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!queried.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn pending_handler_can_resume_only_while_both_admissions_are_live() {
    for (outer, inner, expected) in [
        (BUDGET, BUDGET * 2, StatusCode::SERVICE_UNAVAILABLE),
        (BUDGET * 2, BUDGET, StatusCode::SERVICE_UNAVAILABLE),
        (BUDGET * 2, BUDGET * 2, StatusCode::CREATED),
    ] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let resumed = AtomicBool::new(false);
        let resumed_flag = &resumed;
        let mut run = pin!(admit_response(
            policy(outer),
            request("POST", "/work"),
            |req| async move {
                admit_nested_response(&responder(&req), policy(inner), req, |req| async move {
                    let responder = responder(&req);
                    let registration = responder.observe_admission_response(move |answer| {
                        tx.send(answer.status()).unwrap();
                    });
                    assert!(registration.is_ok());
                    elapse_in_poll(BUDGET);
                    tokio::task::yield_now().await;
                    resumed_flag.store(true, Ordering::SeqCst);
                    elapse_in_poll(BUDGET);
                    responder.acknowledge_response(receipt())
                })
                .await
            }
        ));

        // Poll again before the timer driver runs, as a self-woken handler can.
        let mut cx = Context::from_waker(Waker::noop());
        assert!(run.as_mut().poll(&mut cx).is_pending());
        let Poll::Ready(response) = run.as_mut().poll(&mut cx) else {
            panic!("expected a decision on the second poll");
        };
        assert_eq!(response.status(), expected);
        assert_eq!(
            resumed.load(Ordering::SeqCst),
            expected == StatusCode::CREATED
        );
        assert_eq!(rx.try_recv().unwrap(), response.status());
        assert!(rx.try_recv().is_err());
    }
}

#[path = "typed_interruption.rs"]
mod typed_interruption;
