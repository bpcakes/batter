use super::{BUDGET, Capture, elapse_in_poll, policy, request};
use axum::{
    Extension,
    body::to_bytes,
    extract::MatchedPath,
    http::{Method, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{MethodFilter, post},
};
use batter_axum::{
    AdmittedRequest, GuardedRouter, HttpBoundary, RequestPolicy, ResponseConstructionBudget,
    RouteGroup, low_level::request_admission,
};
use batter_core::{
    cleanup::CleanupBudget,
    lifecycle::{ShutdownBudget, Supervisor},
    operation::{Interruption, OperationContext},
};
use std::{
    future::Future,
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tower::ServiceExt;
use tracing::instrument::WithSubscriber;

fn successful_writes(method: &Method, _: Option<&MatchedPath>, response: &Response) -> bool {
    !method.is_safe() && response.status().is_success()
}

fn successful_writes_outside_reads(
    method: &Method,
    route: Option<&MatchedPath>,
    response: &Response,
) -> bool {
    route.is_none_or(|route| route.as_str() != "/read/{id}")
        && successful_writes(method, route, response)
}

#[tokio::test(start_paused = true)]
async fn the_rule_preserves_only_the_ready_responses_it_acknowledges() {
    for (method, path, route, answer, acknowledged) in [
        ("POST", "/work/7", "/work/{id}", StatusCode::CREATED, true),
        ("DELETE", "/work/7", "/work/{id}", StatusCode::OK, true),
        ("GET", "/work/7", "/work/{id}", StatusCode::OK, false),
        ("POST", "/work/7", "/work/{id}", StatusCode::CONFLICT, false),
        // Declined by route alone: the answer is the rule's, not one Batter assumes.
        ("POST", "/read/7", "/read/{id}", StatusCode::CREATED, false),
    ] {
        let capture = Capture::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let policy = policy(BUDGET).with_acknowledged_responses(move |method, route, response| {
            seen.lock().unwrap().push((
                method.clone(),
                route.map(|route| route.as_str().to_owned()),
                response.status(),
            ));
            successful_writes_outside_reads(method, route, response)
        });
        let handler = move |admitted: AdmittedRequest| async move {
            let observer = admitted
                .interruption_responder()
                .observe_admission_response(move |selected| tx.send(selected.status()).unwrap());
            assert!(observer.is_ok());
            elapse_in_poll(BUDGET);
            (answer, "receipt")
        };
        let client = HttpBoundary::new(policy)
            .assemble(GuardedRouter::new().route(route, axum::routing::any(handler)))
            .await
            .unwrap()
            .in_process();
        let response = client
            .request(request(method, path))
            .with_subscriber(capture.dispatch.clone())
            .await;
        let (status, outcome) = if acknowledged {
            (answer, "succeeded")
        } else {
            (StatusCode::SERVICE_UNAVAILABLE, "deadline_exceeded")
        };
        assert_eq!(response.status(), status, "{method} {path} {answer}");
        assert_eq!(rx.try_recv().unwrap(), status, "{method} {path} {answer}");
        if acknowledged {
            let body = to_bytes(response.into_body(), 128).await.unwrap();
            assert_eq!(body, "receipt", "{method} {path}");
        }
        assert_eq!(
            *asked.lock().unwrap(),
            [(
                Method::from_bytes(method.as_bytes()).unwrap(),
                Some(route.to_owned()),
                answer
            )]
        );
        let text = capture.text();
        let operations: Vec<_> = text
            .lines()
            .filter(|line| line.contains("operation boundary finished"))
            .collect();
        assert_eq!(operations.len(), 1, "{text}");
        assert!(
            operations[0].contains(&format!("outcome=\"{outcome}\"")),
            "{text}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_acknowledged_response_survives_forced_cancellation_in_its_final_poll() {
    for (rule, expected) in [
        (Some(true), StatusCode::CREATED),
        (Some(false), StatusCode::SERVICE_UNAVAILABLE),
        (None, StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let second = Duration::from_secs(1);
        let cleanup = CleanupBudget::new(second, second, second).unwrap();
        // No drain allowance. The supervisor still has to run to cancel, so the handler waits.
        let budget = ShutdownBudget::new(Duration::ZERO, second, second, cleanup).unwrap();
        let mut supervisor = Supervisor::new(budget);
        let handle = supervisor.handle();
        let (started, startup) = tokio::sync::oneshot::channel();
        supervisor
            .register("http-owner", |startup| async move {
                let shutdown = startup.acknowledge_started();
                started.send(()).unwrap();
                shutdown.cancelled().await;
                Ok(shutdown.stopped())
            })
            .unwrap();
        let supervisor = tokio::spawn(supervisor.run_until(std::future::pending()));
        startup.await.unwrap();
        let mut policy = RequestPolicy::new(
            handle.operation_admission(),
            ResponseConstructionBudget::new(Duration::from_secs(60)).unwrap(),
        );
        if let Some(acknowledged) = rule {
            policy = policy.with_acknowledged_responses(move |_, _, _| acknowledged);
        }
        let shutdown = handle.clone();
        let router = axum::Router::new()
            .route(
                "/work",
                post(
                    move |Extension(context): Extension<OperationContext>| async move {
                        shutdown.request();
                        // Blocking keeps this the same poll: the cancellation lands inside it.
                        let started = Instant::now();
                        while context.check() != Err(Interruption::Cancelled) {
                            assert!(started.elapsed() < Duration::from_secs(10));
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        StatusCode::CREATED
                    },
                ),
            )
            .layer(middleware::from_fn_with_state(policy, request_admission));
        let response = router.oneshot(request("POST", "/work")).await.unwrap();
        assert_eq!(response.status(), expected, "rule: {rule:?}");
        assert!(supervisor.await.unwrap().forced_cancellation);
    }
}

#[tokio::test(start_paused = true)]
async fn a_rendered_interruption_keeps_precedence_over_the_rule() {
    for rendered in [false, true] {
        let asked = Arc::new(AtomicUsize::new(0));
        let calls = asked.clone();
        let capture = Capture::new();
        let policy = policy(BUDGET).with_acknowledged_responses(move |_, _, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            true
        });
        let handler = move |admitted: AdmittedRequest| async move {
            elapse_in_poll(BUDGET);
            if rendered {
                admitted
                    .interruption_responder()
                    .render(Interruption::Cancelled)
            } else {
                StatusCode::CREATED.into_response()
            }
        };
        let client = HttpBoundary::new(policy)
            .assemble(GuardedRouter::new().route("/work", post(handler)))
            .await
            .unwrap()
            .in_process();
        let response = client
            .request(request("POST", "/work"))
            .with_subscriber(capture.dispatch.clone())
            .await;
        let (status, outcome, rule_calls) = if rendered {
            (StatusCode::SERVICE_UNAVAILABLE, "cancelled", 0)
        } else {
            (StatusCode::CREATED, "succeeded", 1)
        };
        assert_eq!(response.status(), status, "rendered: {rendered}");
        assert_eq!(
            asked.load(Ordering::SeqCst),
            rule_calls,
            "rendered: {rendered}"
        );
        let text = capture.text();
        assert!(text.contains(&format!("outcome=\"{outcome}\"")), "{text}");
    }
}

#[tokio::test(start_paused = true)]
async fn under_a_rule_a_pending_handler_is_not_resumed_past_its_budget() {
    let resumed = Arc::new(AtomicBool::new(false));
    let flag = resumed.clone();
    let router = axum::Router::new()
        .route(
            "/work",
            post(move || async move {
                elapse_in_poll(BUDGET);
                tokio::task::yield_now().await;
                flag.store(true, Ordering::SeqCst);
                StatusCode::CREATED
            }),
        )
        .layer(middleware::from_fn_with_state(
            policy(BUDGET).with_acknowledged_responses(successful_writes),
            request_admission,
        ));
    let mut run = pin!(router.oneshot(request("POST", "/work")));
    // Poll again before the timer driver runs, as a self-woken handler can.
    let mut cx = Context::from_waker(Waker::noop());
    assert!(run.as_mut().poll(&mut cx).is_pending());
    let Poll::Ready(response) = run.as_mut().poll(&mut cx) else {
        panic!("expected a decision on the second poll");
    };
    assert_eq!(response.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!resumed.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn the_rule_belongs_to_its_policy_and_not_to_typed_handlers() {
    let acknowledging = policy(BUDGET).with_acknowledged_responses(|_, _, _| true);
    let write = || async {
        elapse_in_poll(BUDGET);
        StatusCode::CREATED.into_response()
    };
    let other = RouteGroup::new(
        "other",
        policy(BUDGET),
        GuardedRouter::new().route("/other", post(write)),
    );
    let named = RouteGroup::new(
        "named",
        policy(BUDGET).with_acknowledged_responses(|_, _, _| true),
        GuardedRouter::new().route("/named", post(write)),
    );
    let declining = RouteGroup::new(
        "declining",
        policy(BUDGET).with_acknowledged_responses(|_, _, _| false),
        GuardedRouter::new().route("/declining", post(write)),
    );
    let typed = RouteGroup::new("typed", acknowledging.clone(), GuardedRouter::new())
        .with_response_route("/typed", MethodFilter::POST, move |_| async move {
            write().await.into()
        });
    let client = HttpBoundary::new(acknowledging)
        .with_group(other)
        .unwrap()
        .with_group(named)
        .unwrap()
        .with_group(declining)
        .unwrap()
        .with_group(typed)
        .unwrap()
        .assemble(GuardedRouter::new().route("/work", post(write)))
        .await
        .unwrap()
        .in_process();
    for (path, expected) in [
        ("/work", StatusCode::CREATED),
        ("/named", StatusCode::CREATED),
        ("/declining", StatusCode::SERVICE_UNAVAILABLE),
        ("/other", StatusCode::SERVICE_UNAVAILABLE),
        ("/typed", StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let response = client.request(request("POST", path)).await;
        assert_eq!(response.status(), expected, "{path}");
        to_bytes(response.into_body(), 1024).await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_panicking_rule_leaves_the_response_unacknowledged() {
    for late in [false, true] {
        let capture = Capture::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let policy = policy(BUDGET)
            .with_acknowledged_responses(|_, _, _| panic!("the application's rule is wrong"));
        let handler = move |admitted: AdmittedRequest| async move {
            let observer = admitted
                .interruption_responder()
                .observe_admission_response(move |selected| tx.send(selected.status()).unwrap());
            assert!(observer.is_ok());
            if late {
                elapse_in_poll(BUDGET);
            }
            (StatusCode::CREATED, "receipt")
        };
        let client = HttpBoundary::new(policy)
            .assemble(GuardedRouter::new().route("/work", post(handler)))
            .await
            .unwrap()
            .in_process();
        let response = client
            .request(request("POST", "/work"))
            .with_subscriber(capture.dispatch.clone())
            .await;
        let (status, outcome) = if late {
            (StatusCode::SERVICE_UNAVAILABLE, "deadline_exceeded")
        } else {
            (StatusCode::CREATED, "succeeded")
        };
        assert_eq!(response.status(), status, "late: {late}");
        assert_eq!(rx.try_recv().unwrap(), status, "late: {late}");
        if !late {
            let body = to_bytes(response.into_body(), 128).await.unwrap();
            assert_eq!(body, "receipt");
        }
        let text = capture.text();
        assert!(text.contains(&format!("outcome=\"{outcome}\"")), "{text}");
    }
}

// Typed admission and a policy with a rule check the budget before each poll. A
// policy without one must keep resuming the handler and judge only its answer.
#[tokio::test(start_paused = true)]
async fn a_policy_without_a_rule_still_resumes_a_self_woken_handler() {
    let resumed = Arc::new(AtomicBool::new(false));
    let flag = resumed.clone();
    let router = axum::Router::new()
        .route(
            "/work",
            post(move || async move {
                elapse_in_poll(BUDGET);
                tokio::task::yield_now().await;
                flag.store(true, Ordering::SeqCst);
                StatusCode::CREATED
            }),
        )
        .layer(middleware::from_fn_with_state(
            policy(BUDGET),
            request_admission,
        ));
    let mut run = pin!(router.oneshot(request("POST", "/work")));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(run.as_mut().poll(&mut cx).is_pending());
    let Poll::Ready(response) = run.as_mut().poll(&mut cx) else {
        panic!("expected a decision on the second poll");
    };
    assert_eq!(response.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(resumed.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn the_rule_also_sees_responses_without_a_matched_route() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    let policy = policy(BUDGET).with_acknowledged_responses(move |method, route, response| {
        let route = route.map(|route| route.as_str().to_owned());
        seen.lock()
            .unwrap()
            .push((method.clone(), route, response.status()));
        true
    });
    let router = axum::Router::new()
        .fallback(|| async {
            elapse_in_poll(BUDGET);
            StatusCode::CREATED
        })
        .layer(middleware::from_fn_with_state(policy, request_admission));
    let response = router.oneshot(request("POST", "/unmatched")).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        *asked.lock().unwrap(),
        [(Method::POST, None, StatusCode::CREATED)]
    );
}

fn recording_policy(rule: Option<bool>) -> (RequestPolicy, Arc<Mutex<Vec<StatusCode>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let Some(answer) = rule else {
        return (policy(BUDGET), seen);
    };
    let log = seen.clone();
    let policy = policy(BUDGET).with_acknowledged_responses(move |_, _, response| {
        log.lock().unwrap().push(response.status());
        answer && response.status().is_success()
    });
    (policy, seen)
}

type StackedCase = (
    Option<bool>,
    Option<bool>,
    bool,
    StatusCode,
    &'static [StatusCode],
    &'static [StatusCode],
);

// An inner layer's decision ends at its own boundary: the outer layer sees an
// ordinary response, including an inner interruption, and asks only its rule.
#[tokio::test(start_paused = true)]
async fn each_stacked_admission_layer_asks_only_its_own_rule() {
    const CREATED: StatusCode = StatusCode::CREATED;
    const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
    let cases: [StackedCase; 4] = [
        (
            Some(true),
            Some(true),
            false,
            CREATED,
            &[CREATED],
            &[CREATED],
        ),
        (Some(true), None, true, UNAVAILABLE, &[CREATED], &[]),
        (
            Some(true),
            Some(true),
            true,
            CREATED,
            &[CREATED],
            &[CREATED],
        ),
        (None, Some(true), true, UNAVAILABLE, &[], &[UNAVAILABLE]),
    ];
    for (inner, outer, late, expected, inner_saw, outer_saw) in cases {
        let (inner_policy, inner_seen) = recording_policy(inner);
        let (outer_policy, outer_seen) = recording_policy(outer);
        let router = axum::Router::new()
            .route(
                "/work",
                post(move || async move {
                    if late {
                        elapse_in_poll(BUDGET);
                    }
                    StatusCode::CREATED
                }),
            )
            .layer(middleware::from_fn_with_state(
                inner_policy,
                request_admission,
            ))
            .layer(middleware::from_fn_with_state(
                outer_policy,
                request_admission,
            ));
        let response = router.oneshot(request("POST", "/work")).await.unwrap();
        let case = format!("inner {inner:?}, outer {outer:?}, late {late}");
        assert_eq!(response.status(), expected, "{case}");
        assert_eq!(*inner_seen.lock().unwrap(), inner_saw, "{case}");
        assert_eq!(*outer_seen.lock().unwrap(), outer_saw, "{case}");
    }
}
