//! The test transport accepts only arrival-shaped requests, exactly as the
//! Axum adapter's in-process client does: a whole extension map from an
//! earlier dispatch is refused at entry, before lifecycle admission,
//! authentication, the native quota check or any handler runs. The last two
//! tests replay a map that keeps only the adapter's own request records and
//! one that keeps only Axum's routing records, so each check is exercised
//! without the other.

use super::*;
use axum::{
    extract::{
        ConnectInfo, FromRequestParts, MatchedPath, NestedPath, OriginalUri, Path, RawPathParams,
        rejection::RawPathParamsRejection,
    },
    http::{Extensions, HeaderValue, Uri},
    response::{IntoResponse, Response},
};
use batter_axum::{InProcessRefusal, RequestInterruptionResponder};
use batter_runlimit::http::TestClient;

const REFUSAL_BODY: &str =
    r#"{"code":"internal_error","message":"An internal error occurred","request_id":null}"#;

/// An application extension that a caller attaches to its requests.
#[derive(Clone, Debug)]
struct Label(&'static str);

/// Counts of work behind the entry check: authentication calls, native batch
/// checks, destination handler calls and public probe calls.
type Counts = (usize, usize, usize, usize);

struct Fixture {
    client: TestClient,
    captured: Arc<Mutex<Option<Extensions>>>,
    forwarded: Arc<Mutex<Option<InProcessRefusal>>>,
    authentications: Arc<AtomicUsize>,
    backend: Backend,
    views: Arc<AtomicUsize>,
    probes: Arc<AtomicUsize>,
}

impl Fixture {
    fn new(running: &batter_core::lifecycle::RunningSupervisor) -> Self {
        let captured = Arc::new(Mutex::new(None));
        let forwarded = Arc::new(Mutex::new(None::<InProcessRefusal>));
        let authentications = Arc::new(AtomicUsize::new(0));
        let backend = Backend::new(Mode::Return(allowed()));
        let views = Arc::new(AtomicUsize::new(0));
        let probes = Arc::new(AtomicUsize::new(0));
        let (slot, marker, counted, calls, probed) = (
            captured.clone(),
            forwarded.clone(),
            views.clone(),
            authentications.clone(),
            probes.clone(),
        );
        let routes = Router::new()
            .route(
                "/source/{source_id}",
                post(move |request: Request| {
                    *slot.lock().unwrap() = Some(request.extensions().clone());
                    async { "captured" }
                }),
            )
            .route(
                "/view/{id}",
                post(
                    move |Path(id): Path<u64>,
                          matched: MatchedPath,
                          principal: Authenticated<Principal>,
                          request: Request| {
                        counted.fetch_add(1, Ordering::SeqCst);
                        let extensions = request.extensions();
                        let label = extensions.get::<Label>().map(|label| label.0);
                        let peer = extensions
                            .get::<ConnectInfo<SocketAddr>>()
                            .map(|ConnectInfo(peer)| *peer);
                        let (route, owner) = (matched.as_str().to_owned(), principal.principal().0);
                        async move {
                            format!(
                                "id={id};route={route};owner={owner};label={label:?};peer={peer:?}"
                            )
                        }
                    },
                ),
            )
            .route(
                "/forward",
                post(move || {
                    // A handler that puts a marker it read from an earlier
                    // refusal, and an extension of its own, on its response.
                    let copied = *marker.lock().unwrap();
                    async move {
                        let mut response = "forwarded".into_response();
                        response.extensions_mut().insert(copied.unwrap());
                        response.extensions_mut().insert(Label("kept"));
                        response
                    }
                }),
            );
        let routes = with_unmatched_routes(routes, &captured);
        let hasher = KeyHasher::new([9; 32]).unwrap();
        let client = HttpQuota::new(
            Quota::new(backend.clone()),
            vec![policy("owner", 10)],
            hasher,
            move |input: AuthInput| {
                calls.fetch_add(1, Ordering::SeqCst);
                let authorized = input.headers.get(header::AUTHORIZATION)
                    == Some(&HeaderValue::from_static("Bearer secret-a"));
                async move {
                    if authorized {
                        Ok(Principal("owner-a"))
                    } else {
                        Err(AuthError)
                    }
                }
            },
            |principal: &Principal, _: DirectPeer, subject| subject.derive(principal.0),
        )
        .unwrap()
        .with_public_probes(
            PublicProbes::new()
                .get("/live", move || {
                    probed.fetch_add(1, Ordering::SeqCst);
                    async { "live" }
                })
                .unwrap(),
        )
        .prepare(request_policy(running, 1000), routes)
        .in_process();
        Self {
            client,
            captured,
            forwarded,
            authentications,
            backend,
            views,
            probes,
        }
    }

    fn counts(&self) -> Counts {
        (
            self.authentications.load(Ordering::SeqCst),
            self.backend.calls.load(Ordering::SeqCst),
            self.views.load(Ordering::SeqCst),
            self.probes.load(Ordering::SeqCst),
        )
    }

    /// Serve a labelled request at a captured route and return the whole
    /// extension map its handler saw.
    async fn captured_map(&self) -> Extensions {
        let mut source = request("/source/7", "Bearer secret-a");
        source.extensions_mut().insert(Label("chosen"));
        let response = self.client.request(source, peer()).await;
        assert_eq!(response.status(), StatusCode::OK);
        self.captured.lock().unwrap().take().unwrap()
    }

    /// Serve an `OPTIONS *` request, which reaches the protected root
    /// fallback, and return the whole extension map the fallback saw.
    async fn captured_unmatched_map(&self) -> Extensions {
        let star = Request::builder()
            .method("OPTIONS")
            .uri(Uri::from_static("*"))
            .header(header::AUTHORIZATION, "Bearer secret-a")
            .body(Body::empty())
            .unwrap();
        let response = self.client.request(star, peer()).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        self.captured.lock().unwrap().take().unwrap()
    }
}

/// Add the routes that
/// `a_map_with_only_inherited_batter_records_is_refused_before_authentication`
/// uses: one that echoes the request identity its handler sees, and a
/// protected custom root fallback, which also receives a request no pattern
/// matches, such as `OPTIONS *`.
fn with_unmatched_routes(routes: Router, captured: &Arc<Mutex<Option<Extensions>>>) -> Router {
    let unmatched = captured.clone();
    routes
        .route(
            "/inbound",
            post(|request: Request| async move {
                request
                    .headers()
                    .get("x-request-id")
                    .map(|id| id.to_str().unwrap().to_owned())
                    .unwrap_or_default()
            }),
        )
        .fallback(move |request: Request| {
            *unmatched.lock().unwrap() = Some(request.extensions().clone());
            async { StatusCode::NOT_FOUND }
        })
}

async fn text(response: Response) -> String {
    String::from_utf8(to_bytes(response.into_body(), 4096).await.unwrap().to_vec()).unwrap()
}

#[tokio::test]
async fn a_reused_captured_route_map_is_refused_before_the_protected_assembly() {
    let running = running().await;
    let fixture = Fixture::new(&running);
    let captured = fixture.captured_map().await;
    // The map a handler sees carries the router's routing records and the
    // assembly's own authentication evidence.
    assert!(captured.get::<MatchedPath>().is_some());
    assert!(captured.get::<OriginalUri>().is_some());
    assert!(captured.get::<Authenticated<Principal>>().is_some());
    let before = fixture.counts();

    let capture = Capture::new("info");
    let mut reused = request("/view/9", "Bearer secret-a");
    *reused.extensions_mut() = captured;
    let refused = capture.run(fixture.client.request(reused, peer())).await;

    assert_eq!(refused.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(refused.extensions().get::<InProcessRefusal>().is_some());
    assert!(refused.headers().get("x-request-id").is_none());
    assert_eq!(refused.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(text(refused).await, REFUSAL_BODY);
    assert_eq!(
        fixture.counts(),
        before,
        "authentication, the quota check, a handler or a probe ran"
    );
    let output = capture.text();
    assert_eq!(
        output.matches("in-process request refused").count(),
        1,
        "{output}"
    );
    assert!(output.contains("ERROR"), "{output}");
    assert!(capture.events().is_empty(), "{output}");
    for secret in [
        "/view/9",
        "/source",
        "source_id",
        "secret-a",
        "owner-a",
        "chosen",
    ] {
        assert!(!output.contains(secret), "{secret} in {output}");
    }
    finish(running).await;
}

#[tokio::test]
async fn a_fresh_request_with_application_extensions_reaches_the_assembly_untouched() {
    let running = running().await;
    let fixture = Fixture::new(&running);
    let captured = fixture.captured_map().await;
    let before = fixture.counts();

    // The migration: a fresh request with each application extension copied
    // by type. A caller-chosen peer is replaced by the transport's own.
    let capture = Capture::new("info");
    let mut fresh = request("/view/9", "Bearer secret-a");
    fresh
        .extensions_mut()
        .insert(captured.get::<Label>().unwrap().clone());
    fresh
        .extensions_mut()
        .insert(ConnectInfo::<SocketAddr>("10.0.0.1:1".parse().unwrap()));
    let response = capture.run(fixture.client.request(fresh, peer())).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.extensions().get::<InProcessRefusal>().is_none());
    assert!(response.headers().contains_key("x-request-id"));
    assert_eq!(
        text(response).await,
        r#"id=9;route=/view/{id};owner=owner-a;label=Some("chosen");peer=Some(127.0.0.1:12345)"#
    );
    assert_eq!(
        fixture.counts(),
        (before.0 + 1, before.1 + 1, before.2 + 1, before.3)
    );
    let events = capture.events();
    assert_eq!(events.len(), 1, "{}", capture.text());
    assert!(
        events[0].contains("route=\"/view/{id}\""),
        "{}",
        capture.text()
    );
    assert!(!capture.text().contains("in-process request refused"));
    finish(running).await;
}

#[tokio::test]
async fn a_dispatched_response_drops_a_refusal_marker_the_application_attached() {
    let running = running().await;
    let fixture = Fixture::new(&running);
    let mut alone = request("/forward", "Bearer secret-a");
    alone
        .extensions_mut()
        .insert(OriginalUri(Uri::from_static("/earlier")));
    let refused = fixture.client.request(alone, peer()).await;
    let marker = refused.extensions().get::<InProcessRefusal>().copied();
    assert!(marker.is_some());
    *fixture.forwarded.lock().unwrap() = marker;

    let response = fixture
        .client
        .request(request("/forward", "Bearer secret-a"), peer())
        .await;

    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.extensions().get::<InProcessRefusal>().is_none());
    assert_eq!(
        response.extensions().get::<Label>().map(|label| label.0),
        Some("kept")
    );
    assert_eq!(text(response).await, "forwarded");
    finish(running).await;
}

#[tokio::test]
async fn a_reused_map_is_refused_before_a_public_probe_runs() {
    let running = running().await;
    let fixture = Fixture::new(&running);
    let captured = fixture.captured_map().await;
    let probe = |extensions: Option<Extensions>| {
        let mut request = Request::builder().uri("/live").body(Body::empty()).unwrap();
        if let Some(extensions) = extensions {
            *request.extensions_mut() = extensions;
        }
        request
    };
    let before = fixture.counts();

    let refused = fixture.client.request(probe(Some(captured)), peer()).await;
    assert_eq!(refused.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(refused.extensions().get::<InProcessRefusal>().is_some());
    assert_eq!(text(refused).await, REFUSAL_BODY);
    assert_eq!(fixture.counts(), before, "the public probe ran");

    // The same probe answers a fresh request, so the refusal decided it.
    let fresh = fixture.client.request(probe(None), peer()).await;
    assert_eq!(fresh.status(), StatusCode::OK);
    assert_eq!(text(fresh).await, "live");
    assert_eq!(
        fixture.counts(),
        (before.0, before.1, before.2, before.3 + 1)
    );
    finish(running).await;
}

#[tokio::test]
async fn a_reused_map_is_refused_before_lifecycle_admission() {
    let running = running().await;
    let fixture = Fixture::new(&running);
    let captured = fixture.captured_map().await;
    running.handle().request();
    let before = fixture.counts();

    // Draining admission answers a fresh request itself, before authentication.
    let fresh = fixture
        .client
        .request(request("/view/9", "Bearer secret-a"), peer())
        .await;
    assert_eq!(fresh.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(fresh.extensions().get::<InProcessRefusal>().is_none());

    // A reused map is refused at entry instead, with the marker and not 503.
    let mut reused = request("/view/9", "Bearer secret-a");
    *reused.extensions_mut() = captured;
    let refused = fixture.client.request(reused, peer()).await;
    assert_eq!(refused.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(refused.extensions().get::<InProcessRefusal>().is_some());
    assert_eq!(text(refused).await, REFUSAL_BODY);
    assert_eq!(fixture.counts(), before);
    finish(running).await;
}

/// No record that Axum routing writes is left in the map, so only the
/// adapter's own records can refuse it.
async fn assert_no_routing_record(extensions: &Extensions) {
    assert!(extensions.get::<MatchedPath>().is_none());
    assert!(extensions.get::<NestedPath>().is_none());
    assert!(extensions.get::<OriginalUri>().is_none());
    let mut probe = Request::new(());
    *probe.extensions_mut() = extensions.clone();
    let (mut parts, ()) = probe.into_parts();
    assert!(matches!(
        RawPathParams::from_request_parts(&mut parts, &()).await,
        Err(RawPathParamsRejection::MissingPathParams(_))
    ));
}

/// A map that keeps the adapter's own observation and operational records
/// with no Axum record left is refused like any other reused map, before
/// authentication and the quota check. Until `batter-28kb` this was accepted,
/// authenticated and charged, and answered without fresh correlation.
#[tokio::test]
async fn a_map_with_only_inherited_batter_records_is_refused_before_authentication() {
    let running = running().await;
    let fixture = Fixture::new(&running);

    // A fresh request gets a generated identity that replaces the client's.
    let fresh = fixture
        .client
        .request(request("/inbound", "Bearer secret-a"), peer())
        .await;
    assert_eq!(fresh.status(), StatusCode::OK);
    let generated = fresh.headers()["x-request-id"].to_str().unwrap().to_owned();
    assert_eq!(text(fresh).await, generated);

    // The map of a dispatch no pattern matched carries `OriginalUri` as its
    // only detected record, and is refused while it does.
    let mut unmatched = fixture.captured_unmatched_map().await;
    assert_eq!(unmatched.get::<OriginalUri>().unwrap().0, "*");
    assert!(unmatched.get::<MatchedPath>().is_none());
    let mut whole = request("/inbound", "Bearer secret-a");
    *whole.extensions_mut() = unmatched.clone();
    let refused = fixture.client.request(whole, peer()).await;
    assert!(refused.extensions().get::<InProcessRefusal>().is_some());

    // Once the caller removes the routing record and admission's responder,
    // neither the routing check nor the responder check can trigger, so the
    // inherited private Batter records are what refuse it.
    unmatched.remove::<OriginalUri>();
    assert!(unmatched.remove::<RequestInterruptionResponder>().is_some());
    assert_no_routing_record(&unmatched).await;
    let before = fixture.counts();
    let capture = Capture::new("info");
    let mut reused = request("/inbound", "Bearer secret-a");
    *reused.extensions_mut() = unmatched;
    let refused = capture.run(fixture.client.request(reused, peer())).await;

    assert_eq!(refused.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(refused.extensions().get::<InProcessRefusal>().is_some());
    assert!(refused.headers().get("x-request-id").is_none());
    assert_eq!(text(refused).await, REFUSAL_BODY);
    assert_eq!(
        fixture.counts(),
        before,
        "authentication, the quota check, a handler or a probe ran"
    );
    let output = capture.text();
    assert_eq!(
        output.matches("in-process request refused").count(),
        1,
        "{output}"
    );
    assert!(capture.events().is_empty(), "{output}");
    finish(running).await;
}

#[tokio::test]
async fn a_map_with_only_axum_routing_records_is_refused_before_the_protected_assembly() {
    let running = running().await;
    let fixture = Fixture::new(&running);
    // A bare Axum router writes its routing records and none of Batter's,
    // so only the routing check can refuse what it captured.
    let slot = Arc::new(Mutex::new(None));
    let inner = slot.clone();
    let bare = Router::new().route(
        "/source/{source_id}",
        axum::routing::any(move |request: Request| {
            *inner.lock().unwrap() = Some(request.extensions().clone());
            async { "captured" }
        }),
    );
    batter_axum::low_level::RouterClient::new(bare)
        .request(request("/source/7", "Bearer secret-a"))
        .await;
    let captured = slot.lock().unwrap().take().unwrap();
    assert!(captured.get::<MatchedPath>().is_some());
    assert!(captured.get::<Authenticated<Principal>>().is_none());
    let before = fixture.counts();

    let mut reused = request("/view/9", "Bearer secret-a");
    *reused.extensions_mut() = captured;
    let refused = fixture.client.request(reused, peer()).await;
    assert_eq!(refused.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(refused.extensions().get::<InProcessRefusal>().is_some());
    assert_eq!(
        fixture.counts(),
        before,
        "authentication, the quota check, a handler or a probe ran"
    );
    finish(running).await;
}
