use super::*;
use http_body::Body as _;
use std::{io, pin::pin, time::Duration};
use tokio::time::timeout;

async fn pending<F: Future>(future: Pin<&mut F>) -> bool {
    let mut future = future;
    std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx).is_pending())).await
}

#[tokio::test]
async fn destroyed_waits_for_the_service_and_every_response_body() {
    let connections = Connections::new();
    timeout(Duration::from_secs(1), connections.destroyed())
        .await
        .expect("nothing is tracked yet");

    let mut service = ConnectionService {
        inner: tower::service_fn(|_request: Request| async {
            Ok::<_, Infallible>(Response::new(Body::from("body")))
        }),
        transport: TransportCompletion::untracked(),
        token: connections.token(),
    };
    let response = service.call(Request::new(Body::empty())).await.unwrap();
    assert!(pending(pin!(connections.destroyed())).await);
    drop(service);
    assert!(pending(pin!(connections.destroyed())).await);
    assert_eq!(response.body().size_hint().exact(), Some(4));
    assert!(!response.body().is_end_stream());

    let waiting = connections.destroyed();
    drop(response);
    timeout(Duration::from_secs(1), waiting)
        .await
        .expect("the last body released its token");
}

#[tokio::test]
async fn a_ready_response_future_hands_its_token_to_the_body() {
    let connections = Connections::new();
    let mut service = ConnectionService {
        inner: tower::service_fn(|_request: Request| async {
            Ok::<_, Infallible>(Response::new(Body::empty()))
        }),
        transport: TransportCompletion::untracked(),
        token: connections.token(),
    };
    let mut responding = pin!(service.call(Request::new(Body::empty())));
    drop(service);
    let response = std::future::poll_fn(|cx| responding.as_mut().poll(cx))
        .await
        .unwrap();
    assert!(responding.token.is_none());
    assert_eq!(connections.0.len(), 1);
    drop(response);
    assert_eq!(connections.0.len(), 0);
}

#[tokio::test]
async fn an_error_return_still_waits_for_every_connection() {
    let connections = Connections::new();
    let body = connections.token();
    let mut after =
        pin!(connections.after(async { Err::<(), _>(io::Error::other("serving failed")) }));
    assert!(pending(after.as_mut()).await);
    drop(body);
    let served = timeout(Duration::from_secs(1), after)
        .await
        .expect("the last holder released its token");
    assert_eq!(served.unwrap_err().to_string(), "serving failed");
}

#[tokio::test]
async fn destroyed_waits_for_the_transport_after_the_service_drops() {
    let connections = Connections::new();
    let transport = connections.transport();
    let service = ConnectionService {
        inner: tower::service_fn(|_request: Request| async {
            Ok::<_, Infallible>(Response::new(Body::empty()))
        }),
        transport: transport.clone(),
        token: connections.token(),
    };
    let mut waiting = pin!(connections.destroyed());
    assert!(pending(waiting.as_mut()).await);
    drop(service);
    assert!(pending(waiting.as_mut()).await);
    transport.release();
    timeout(Duration::from_secs(1), waiting)
        .await
        .expect("transport release unblocks destroyed");
}

#[tokio::test]
async fn only_http1_upgrade_eligible_requests_release_the_transport_token() {
    async fn releases_transport(version: Version, method: Method, upgrade: Option<&str>) -> bool {
        let connections = Connections::new();
        let transport = connections.transport();
        let mut service = ConnectionService {
            inner: tower::service_fn(|_request: Request| async {
                Ok::<_, Infallible>(Response::new(Body::empty()))
            }),
            transport: transport.clone(),
            token: connections.token(),
        };
        let mut builder = Request::builder().version(version).method(method);
        if let Some(protocol) = upgrade {
            builder = builder.header(header::UPGRADE, protocol);
        }
        let response = service
            .call(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        drop(response);
        drop(service);
        let released = connections.0.is_empty();
        drop(transport);
        released
    }

    assert!(releases_transport(Version::HTTP_11, Method::GET, Some("raw")).await);
    assert!(releases_transport(Version::HTTP_11, Method::CONNECT, None).await);
    assert!(releases_transport(Version::HTTP_11, Method::CONNECT, Some("raw")).await);
    assert!(releases_transport(Version::HTTP_10, Method::CONNECT, None).await);

    assert!(!releases_transport(Version::HTTP_11, Method::GET, None).await);
    assert!(!releases_transport(Version::HTTP_10, Method::GET, Some("raw")).await);
    assert!(!releases_transport(Version::HTTP_10, Method::CONNECT, Some("raw")).await);
    assert!(!releases_transport(Version::HTTP_2, Method::GET, None).await);
    assert!(!releases_transport(Version::HTTP_2, Method::CONNECT, None).await);
    assert!(!releases_transport(Version::HTTP_2, Method::GET, Some("raw")).await);
}
