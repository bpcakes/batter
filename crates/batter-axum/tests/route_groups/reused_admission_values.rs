//! The public values request admission installs: its interruption responder,
//! which no caller can build, refuses a request at client entry, while an
//! operation context on its own is a caller's choice.

use super::{
    reused_request_state::{captured_behind, rebuild, through},
    reused_routing::{Fixture, Label, assert_refusal, get_request, reusing},
    support::{SECOND, body_text, count, ready_handle, request_policy},
};
use axum::{
    Extension, Router,
    extract::{ConnectInfo, Request},
    http::{Extensions, StatusCode, request::Parts},
    middleware::from_fn_with_state,
    response::{IntoResponse, Response},
    routing::get,
};
use batter_axum::{
    GuardedRouter, HttpBoundary, InProcessRefusal, ProbePath, RequestInterruptionResponder,
    low_level,
};
use batter_core::{
    lifecycle::ShutdownHandle,
    operation::{OperationContext, RootDeadline},
};
use std::{convert::Infallible, net::SocketAddr};
use tokio::time::Instant;
use tower::Layer;

/// A map captured behind `request_admission` alone, outside the operational
/// wrapper: admission records no admission there and inserts only its public
/// context and interruption responder.
async fn admitted_alone() -> Extensions {
    let policy = request_policy(&ready_handle(), SECOND);
    let captured = captured_behind(|service| {
        from_fn_with_state(policy, low_level::request_admission).layer(service)
    })
    .await;
    // The earlier request's context was cancelled when its response was built.
    assert!(captured.get::<OperationContext>().unwrap().check().is_err());
    assert!(captured.get::<RequestInterruptionResponder>().is_some());
    // The arriving map was empty, so these two are everything it holds: no
    // private record is there to refuse it instead.
    assert_eq!(captured.len(), 2);
    captured
}

#[tokio::test]
async fn a_map_captured_behind_request_admission_alone_is_refused() {
    let fixture = Fixture::new().await;
    let captured = admitted_alone().await;

    // It carries no private record. The responder, which only admission can
    // make, is what refuses it, before the boundary's own admission runs.
    fixture
        .assert_refused(reusing("/context", captured.clone()))
        .await;

    // With the responder removed, what is left is a context alone, which is
    // a caller's choice: the same map is served.
    let mut without = captured;
    assert!(without.remove::<RequestInterruptionResponder>().is_some());
    let served = fixture.client.request(reusing("/context", without)).await;
    assert_eq!(served.status(), StatusCode::OK);
    assert_eq!(body_text(served).await, "live");

    // The same route serves an arriving request under a fresh context.
    let fresh = fixture.client.request(get_request("/context")).await;
    assert_eq!(fresh.status(), StatusCode::OK);
    assert_eq!(body_text(fresh).await, "live");
}

/// What a renderer that runs outside admission finds in its request metadata.
fn inherited(parts: &Parts) -> Response {
    let context = match parts.extensions.get::<OperationContext>() {
        None => "none",
        Some(context) if context.check().is_ok() => "live",
        Some(_) => "cancelled",
    };
    let responder = parts
        .extensions
        .get::<RequestInterruptionResponder>()
        .is_some();
    format!("context={context} responder={responder}").into_response()
}

/// A boundary whose liveness probe and fallback render what they receive.
async fn rendering_boundary() -> batter_axum::InProcessClient {
    HttpBoundary::new(request_policy(&ready_handle(), SECOND))
        .with_rendered_liveness(ProbePath::new("/live").unwrap(), inherited)
        .unwrap()
        .with_rendered_fallback(inherited)
        .unwrap()
        .assemble(GuardedRouter::new().route("/work", get(|| async { "ok" })))
        .await
        .unwrap()
        .in_process()
}

/// An inherited admission context no longer reaches code that runs outside
/// admission: the responder beside it refuses the request first.
#[tokio::test]
async fn an_inherited_admission_context_is_refused_before_code_outside_admission() {
    let client = rendering_boundary().await;
    for path in ["/live", "/missing"] {
        // An arriving request reaches these renderers with no context.
        let fresh = client.request(get_request(path)).await;
        assert_eq!(
            body_text(fresh).await,
            "context=none responder=false",
            "{path}"
        );
        // The renderer never runs for the reused map.
        let reused = client.request(reusing(path, admitted_alone().await)).await;
        assert_refusal(reused).await;
    }

    // A caller-composed router with no admission of its own refuses it too.
    let composed = low_level::RouterClient::new(Router::new().route(
        "/context",
        get(
            |Extension(context): Extension<OperationContext>| async move {
                if context.check().is_ok() {
                    "live"
                } else {
                    "cancelled"
                }
            },
        ),
    ));
    let reused = composed
        .request(reusing("/context", admitted_alone().await))
        .await;
    assert_refusal(reused).await;
    // The same router serves a request that carries only a context the
    // caller built.
    let mut built = Extensions::new();
    built.insert(
        ready_handle()
            .operation_admission()
            .admit_root(RootDeadline::at(Instant::now() + SECOND))
            .unwrap()
            .into_context(),
    );
    let served = composed.request(reusing("/context", built)).await;
    assert!(served.extensions().get::<InProcessRefusal>().is_none());
    assert_eq!(body_text(served).await, "live");

    // Admission's own failure renderer receives the arriving parts: a
    // boundary that is still starting refuses admission and renders them.
    let (starting, _approval) = ShutdownHandle::new_with_readiness_approval();
    let policy =
        request_policy(&starting, SECOND).with_failure_renderer(|_, parts| inherited(parts));
    let refusing = HttpBoundary::new(policy)
        .assemble(GuardedRouter::new().route("/work", get(|| async { "ok" })))
        .await
        .unwrap()
        .in_process();
    let fresh = refusing.request(get_request("/work")).await;
    assert_eq!(body_text(fresh).await, "context=none responder=false");
    let reused = refusing
        .request(reusing("/work", admitted_alone().await))
        .await;
    assert_refusal(reused).await;
}

#[tokio::test]
async fn a_live_request_forwarded_from_behind_request_admission_is_refused_and_a_rebuilt_one_is_served()
 {
    let fixture = Fixture::new().await;
    let admitted = |rebuilt: bool| {
        let client = fixture.client.clone();
        let forward = tower::service_fn(move |request: Request| {
            let client = client.clone();
            async move {
                let request = if rebuilt {
                    // The documented rebuild copies the application's label;
                    // the peer the destination reads is copied the same way.
                    let peer = request.extensions().get::<ConnectInfo<SocketAddr>>();
                    let peer = peer.cloned().unwrap();
                    let mut rebuilt = rebuild(request);
                    rebuilt.extensions_mut().insert(peer);
                    rebuilt
                } else {
                    request
                };
                Ok::<_, Infallible>(client.request(request).await)
            }
        });
        from_fn_with_state(
            request_policy(&ready_handle(), SECOND),
            low_level::request_admission,
        )
        .layer(forward)
    };
    // An arrival with a peer and an application extension, so the live
    // request holds them beside admission's responder and context.
    let peer: SocketAddr = "192.0.2.10:4100".parse().unwrap();
    let arrival = || {
        let mut request = get_request("/view/9");
        request.extensions_mut().insert(ConnectInfo(peer));
        request.extensions_mut().insert(Label("carried"));
        request
    };

    // The wrapper is not a client, so the forwarded marker is visible, and
    // no application layer or handler of the destination ran.
    let entered = fixture.entered();
    let refused = through(admitted(false), arrival()).await;
    assert_refusal(refused).await;
    assert_eq!(fixture.entered(), entered, "an application layer ran");
    assert_eq!(count(&fixture.views), 0);

    // The rebuilt request carries neither admission value. The boundary
    // admits it itself, and the destination sees the arrival's peer and label.
    let served = through(admitted(true), arrival()).await;
    assert_eq!(served.status(), StatusCode::OK);
    assert_eq!(
        body_text(served).await,
        format!("id=9;route=/view/{{id}};label=Some(\"carried\");peer=Some({peer})")
    );
    assert_eq!(count(&fixture.views), 1);
}

/// Each admission value on its own. The responder cannot be built outside
/// the adapter, so it refuses the request. The context can, so a request
/// that carries only a context is a caller's choice and is served.
#[tokio::test]
async fn the_responder_alone_is_refused_and_a_context_alone_is_a_callers_choice() {
    let client = rendering_boundary().await;
    let captured = admitted_alone().await;

    let mut responder = Extensions::new();
    responder.insert(
        captured
            .get::<RequestInterruptionResponder>()
            .cloned()
            .unwrap(),
    );
    assert_refusal(client.request(reusing("/live", responder)).await).await;

    // A copied context is the earlier request's, already cancelled; a
    // context the caller builds is live. Code outside admission sees either.
    let copied = captured.get::<OperationContext>().cloned().unwrap();
    let built = ready_handle()
        .operation_admission()
        .admit_root(RootDeadline::at(Instant::now() + SECOND))
        .unwrap()
        .into_context();
    for (context, seen) in [(copied, "cancelled"), (built, "live")] {
        for path in ["/live", "/missing"] {
            let mut alone = Extensions::new();
            alone.insert(context.clone());
            let response = client.request(reusing(path, alone)).await;
            assert!(response.extensions().get::<InProcessRefusal>().is_none());
            assert_eq!(
                body_text(response).await,
                format!("context={seen} responder=false"),
                "{path}"
            );
        }
    }

    // An admitted route never sees the caller's context: admission installs
    // a fresh one in its place.
    let fixture = Fixture::new().await;
    let mut alone = Extensions::new();
    alone.insert(captured.get::<OperationContext>().cloned().unwrap());
    let response = fixture.client.request(reusing("/context", alone)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_text(response).await, "live");
}
