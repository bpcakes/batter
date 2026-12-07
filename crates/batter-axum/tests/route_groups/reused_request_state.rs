//! Batter's own private request records, and a live request another router
//! already dispatched, are refused at client entry like a reused routing map.
//! A copied `CorrelationId` is accepted and replaced; request admission's
//! public values are covered in `reused_admission_values.rs`.

use super::{
    reused_routing::{Fixture, Label, assert_refusal, get_request, raw_params, reusing},
    support::{SECOND, body_text, count, ready_handle, request_policy},
};
use axum::{
    Router,
    body::Body,
    extract::{MatchedPath, NestedPath, OriginalUri, Request, rejection::RawPathParamsRejection},
    http::{Extensions, Method, StatusCode, Version},
    middleware::{from_fn, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::any,
};
use batter_axum::{CorrelationId, InProcessRefusal, RequestInterruptionResponder, low_level};
use std::{
    convert::Infallible,
    future::{Ready, ready},
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use tower::{Layer, Service, ServiceExt};

/// No record that Axum routing writes is left in the map.
async fn assert_no_routing_record(extensions: &Extensions) {
    assert!(extensions.get::<MatchedPath>().is_none());
    assert!(extensions.get::<NestedPath>().is_none());
    assert!(extensions.get::<OriginalUri>().is_none());
    assert!(matches!(
        raw_params(extensions).await,
        Err(RawPathParamsRejection::MissingPathParams(_))
    ));
}

#[tokio::test]
async fn a_map_with_only_batter_records_is_refused() {
    let fixture = Fixture::new().await;
    // A path no route pattern can match reaches the boundary's catch-all
    // fallback with the original URI as its only routing record.
    let asterisk = Request::builder()
        .method(Method::OPTIONS)
        .uri("*")
        .body(Body::empty())
        .unwrap();
    let mut captured = fixture.captured(asterisk).await;
    assert!(captured.remove::<OriginalUri>().is_some());
    // Remove admission's interruption responder too, so only private records
    // remain to trigger the refusal.
    assert!(captured.remove::<RequestInterruptionResponder>().is_some());
    assert_no_routing_record(&captured).await;
    // What remains is the boundary's own state for the earlier request.
    assert!(captured.get::<CorrelationId>().is_some());

    fixture.assert_refused(reusing("/view/9", captured)).await;
    assert_eq!(count(&fixture.views), 0);
}

/// A service that is not a `Router`, so it writes no routing record, and
/// keeps the extensions of the last request it served.
#[derive(Clone, Default)]
pub struct Recorder(Arc<Mutex<Option<Extensions>>>);

impl Service<Request> for Recorder {
    type Response = Response;
    type Error = Infallible;
    type Future = Ready<Result<Response, Infallible>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request) -> Self::Future {
        *self.0.lock().unwrap() = Some(request.extensions().clone());
        ready(Ok(StatusCode::OK.into_response()))
    }
}

/// The extensions a [`Recorder`] saw behind the wrapper `wrap` builds.
pub async fn captured_behind<S>(wrap: impl FnOnce(Recorder) -> S) -> Extensions
where
    S: Service<Request, Response = Response, Error = Infallible>,
{
    let recorder = Recorder::default();
    through(wrap(recorder.clone()), get_request("/anything")).await;
    let captured = recorder.0.lock().unwrap().take().unwrap();
    assert_no_routing_record(&captured).await;
    captured
}

#[tokio::test]
async fn a_map_captured_behind_a_low_level_wrapper_is_refused() {
    let fixture = Fixture::new().await;
    let policy = request_policy(&ready_handle(), SECOND);

    // The observer alone leaves only its observation record.
    let observed = captured_behind(|service| from_fn(low_level::observe_http).layer(service)).await;
    assert!(observed.get::<CorrelationId>().is_none());
    // The operational wrappers add their marker beside the observer's
    // record, and the quota wrapper its quota record. `request_scope`
    // records its own observation even outside a supported composition.
    let mut scoped = captured_behind(|service| {
        from_fn_with_state(policy, low_level::request_scope).layer(service)
    })
    .await;
    // Remove admission's responder so `request_scope`'s own observation record
    // is what refuses this map.
    assert!(scoped.remove::<RequestInterruptionResponder>().is_some());
    let captured = [
        captured_behind(|service| from_fn(low_level::operational_http).layer(service)).await,
        captured_behind(|service| from_fn(low_level::operational_http_with_quota).layer(service))
            .await,
        scoped,
    ];
    assert!(captured[0].get::<CorrelationId>().is_some());
    assert!(captured[1].get::<CorrelationId>().is_some());

    for map in [observed].into_iter().chain(captured) {
        assert!(map.get::<RequestInterruptionResponder>().is_none());
        fixture.assert_refused(reusing("/view/9", map)).await;
    }
    assert_eq!(count(&fixture.views), 0);
}

#[tokio::test]
async fn a_public_correlation_copied_by_type_is_replaced_not_refused() {
    let fixture = Fixture::new().await;
    let captured = fixture.captured_at("/source/7").await;
    let earlier = captured.get::<CorrelationId>().cloned().unwrap();

    // The public correlation value is application-visible metadata, not one
    // of the boundary's private records.
    let mut fresh = get_request("/view/9");
    fresh.extensions_mut().insert(earlier.clone());
    let response = fixture.client.request(fresh).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.extensions().get::<InProcessRefusal>().is_none());
    let generated = response.headers()["x-request-id"].to_str().unwrap();
    assert_ne!(generated, earlier.as_str());
    assert_eq!(count(&fixture.views), 1);
}

/// The documented migration for a request another router hands on: a fresh
/// request from the arrival's own parts, with each application extension
/// copied by type.
pub fn rebuild(arrival: Request) -> Request {
    let (parts, body) = arrival.into_parts();
    let mut request = Request::builder()
        .method(parts.method)
        .version(parts.version)
        .uri(parts.uri)
        .body(body)
        .unwrap();
    *request.headers_mut() = parts.headers;
    if let Some(label) = parts.extensions.get::<Label>() {
        request.extensions_mut().insert(label.clone());
    }
    request
}

/// A request carrying a method, version, header, body and application
/// extension that the destination's `/echo` route reports.
fn arrival(path: &str) -> Request {
    let mut request = Request::builder()
        .method(Method::POST)
        .version(Version::HTTP_2)
        .uri(path)
        .header("x-scenario", "forwarded")
        .body(Body::from("payload"))
        .unwrap();
    request.extensions_mut().insert(Label("carried"));
    request
}

#[tokio::test]
async fn a_live_request_forwarded_by_an_outer_router_is_refused_and_a_rebuilt_one_is_served() {
    let fixture = Fixture::new().await;
    let (forwarding, rebuilding, nested, mounted) = (
        fixture.client.clone(),
        fixture.client.clone(),
        fixture.client.clone(),
        fixture.client.clone(),
    );
    let outer = Router::new()
        .route(
            "/echo",
            any(move |request: Request| {
                let client = rebuilding.clone();
                async move { client.request(rebuild(request)).await }
            }),
        )
        .nest(
            "/nested",
            Router::new().route(
                "/echo",
                any(move |request: Request| {
                    let client = nested.clone();
                    async move { client.request(rebuild(request)).await }
                }),
            ),
        )
        .nest_service(
            "/mounted",
            tower::service_fn(move |request: Request| {
                let client = mounted.clone();
                async move { Ok::<_, Infallible>(client.request(rebuild(request)).await) }
            }),
        )
        .fallback(move |request: Request| {
            let client = forwarding.clone();
            // The outer router's own dispatch already wrote routing records.
            async move { client.request(request).await }
        });

    let entered = fixture.entered();
    let refused = outer.clone().oneshot(get_request("/view/9")).await.unwrap();
    // The outer router is not a client, so the forwarded marker is visible.
    assert_refusal(refused).await;
    assert_eq!(fixture.entered(), entered, "an application layer ran");
    assert_eq!(count(&fixture.views), 0);

    // The rebuilt request keeps the arrival's method, version, target,
    // headers, body and copied application extension.
    let served = outer.clone().oneshot(arrival("/echo")).await.unwrap();
    assert_eq!(served.status(), StatusCode::OK);
    assert_eq!(
        body_text(served).await,
        r#"POST HTTP/2.0 /echo scenario=Some("forwarded") label=Some("carried") body=payload"#
    );

    // Under `nest` and `nest_service` the arrival's target is the path below
    // the mount, so the rebuilt request is dispatched there.
    for path in ["/nested/echo", "/mounted/echo"] {
        let served = outer.clone().oneshot(arrival(path)).await.unwrap();
        assert_eq!(served.status(), StatusCode::OK, "{path}");
        assert_eq!(
            body_text(served).await,
            r#"POST HTTP/2.0 /echo scenario=Some("forwarded") label=Some("carried") body=payload"#,
            "{path}"
        );
    }
}

/// Send `request` through `wrapper`, whose response the caller inspects.
pub async fn through<S>(wrapper: S, request: Request) -> Response
where
    S: tower::Service<Request, Response = Response, Error = Infallible>,
{
    wrapper.oneshot(request).await.unwrap()
}

#[tokio::test]
async fn a_live_request_forwarded_from_inside_a_low_level_wrapper_is_refused() {
    let fixture = Fixture::new().await;
    let client = fixture.client.clone();
    let forward = tower::service_fn(move |request: Request| {
        let client = client.clone();
        async move { Ok::<_, Infallible>(client.request(request).await) }
    });
    let policy = request_policy(&ready_handle(), SECOND);
    let entered = fixture.entered();

    // No router ran, so each wrapper's own record is what refuses it. The
    // plain observer passes the refusal through untouched.
    let observed = from_fn(low_level::observe_http).layer(forward.clone());
    assert_refusal(through(observed, get_request("/view/9")).await).await;

    // The other wrappers rewrite the refused response on the way out, but
    // the marker survives each of them.
    let refused = [
        through(
            from_fn(low_level::operational_http).layer(forward.clone()),
            get_request("/view/9"),
        )
        .await,
        through(
            from_fn(low_level::operational_http_with_quota).layer(forward.clone()),
            get_request("/view/9"),
        )
        .await,
        through(
            from_fn_with_state(policy, low_level::request_scope).layer(forward.clone()),
            get_request("/view/9"),
        )
        .await,
    ];
    for (index, response) in refused.into_iter().enumerate() {
        assert_eq!(
            response.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "{index}"
        );
        assert!(
            response.extensions().get::<InProcessRefusal>().is_some(),
            "{index}"
        );
    }
    assert_eq!(fixture.entered(), entered, "an application layer ran");
    assert_eq!(count(&fixture.views), 0);

    // A rebuilt request passes the same wrapper.
    let observed = from_fn(low_level::observe_http).layer(tower::service_fn({
        let client = fixture.client.clone();
        move |request: Request| {
            let client = client.clone();
            async move { Ok::<_, Infallible>(client.request(rebuild(request)).await) }
        }
    }));
    let served = through(observed, get_request("/view/9")).await;
    assert_eq!(served.status(), StatusCode::OK);
    assert_eq!(count(&fixture.views), 1);
}
