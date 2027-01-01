use super::ForcedCloseIo;
use crate::lock;
use axum::{
    body::{Body, Bytes},
    extract::Request,
    http::{Method, Version, header},
    response::Response,
    serve::{IncomingStream, Listener},
};
use http_body::{Frame, SizeHint};
use pin_project_lite::pin_project;
use std::{
    convert::Infallible,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, ready},
};
use tokio_util::task::{TaskTracker, task_tracker::TaskTrackerToken};
use tower::Service;

#[derive(Clone, Default)]
pub(super) struct Connections(TaskTracker);

impl Connections {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn transport(&self) -> TransportCompletion {
        TransportCompletion(Arc::new(Mutex::new(Some(self.token()))))
    }

    pub(super) fn track<M>(&self, make_service: M) -> Tracked<M> {
        Tracked {
            inner: make_service,
            connections: self.clone(),
        }
    }

    pub(super) async fn destroyed(&self) {
        self.0.close();
        self.0.wait().await;
    }

    pub(super) async fn after(
        &self,
        serving: impl IntoFuture<Output = std::io::Result<()>>,
    ) -> std::io::Result<()> {
        let served = serving.await;
        self.destroyed().await;
        served
    }

    // `token` stays taken until the body is destroyed.
    pub(super) fn holding(token: TaskTrackerToken, inner: Body) -> Body {
        Body::new(ConnectionBody {
            inner,
            _token: Some(token),
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn token(&self) -> TaskTrackerToken {
        self.0.token()
    }
}

#[derive(Clone, Default)]
pub(super) struct TransportCompletion(Arc<Mutex<Option<TaskTrackerToken>>>);

impl TransportCompletion {
    #[cfg(test)]
    pub(super) fn untracked() -> Self {
        Self::default()
    }

    pub(super) fn release(&self) {
        let token = lock(&self.0).take();
        drop(token);
    }
}

// Mirrors Hyper's HTTP/1 `wants_upgrade`: HTTP/1.1 `Upgrade` or `CONNECT`, and
// HTTP/1.0 `CONNECT` without `Upgrade`. HTTP/2 `CONNECT` wraps a stream bridge
// rather than detaching the underlying transport.
pub(super) fn may_hand_off_http1_transport<B>(request: &axum::http::Request<B>) -> bool {
    match request.version() {
        Version::HTTP_11 => {
            request.method() == Method::CONNECT || request.headers().contains_key(header::UPGRADE)
        }
        Version::HTTP_10 => {
            request.method() == Method::CONNECT && !request.headers().contains_key(header::UPGRADE)
        }
        _ => false,
    }
}

#[derive(Clone)]
pub(super) struct Tracked<M> {
    inner: M,
    connections: Connections,
}

impl<'a, L, I, M> Service<IncomingStream<'a, L>> for Tracked<M>
where
    L: Listener<Io = ForcedCloseIo<I>>,
    M: Service<IncomingStream<'a, L>, Error = Infallible>,
{
    type Response = ConnectionService<M::Response>;
    type Error = Infallible;
    type Future = Connecting<M::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, stream: IncomingStream<'a, L>) -> Self::Future {
        let transport = stream.io().completion();
        Connecting {
            inner: self.inner.call(stream),
            connections: self.connections.clone(),
            transport,
        }
    }
}

pin_project! {
    pub(super) struct Connecting<F> {
        #[pin]
        inner: F,
        connections: Connections,
        transport: TransportCompletion,
    }
}

impl<F, S> Future for Connecting<F>
where
    F: Future<Output = Result<S, Infallible>>,
{
    type Output = Result<ConnectionService<S>, Infallible>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let inner = ready!(this.inner.poll(cx))?;
        Poll::Ready(Ok(ConnectionService {
            inner,
            transport: this.transport.clone(),
            token: this.connections.token(),
        }))
    }
}

// `token` is declared last so it releases only after the service is dropped;
// `transport` releases on `ForcedCloseIo` teardown or eagerly on HTTP/1
// upgrade-eligible requests (safe under Hyper HTTP/1's `conn`-before-`service` drop order).
#[derive(Clone)]
pub(super) struct ConnectionService<S> {
    inner: S,
    transport: TransportCompletion,
    token: TaskTrackerToken,
}

impl<S> Service<Request> for ConnectionService<S>
where
    S: Service<Request, Response = Response, Error = Infallible>,
{
    type Response = Response;
    type Error = Infallible;
    type Future = Responding<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request) -> Self::Future {
        if may_hand_off_http1_transport(&request) {
            self.transport.release();
        }
        Responding {
            inner: self.inner.call(request),
            token: Some(self.token.clone()),
        }
    }
}

pin_project! {
    pub(super) struct Responding<F> {
        #[pin]
        inner: F,
        token: Option<TaskTrackerToken>,
    }
}

impl<F> Future for Responding<F>
where
    F: Future<Output = Result<Response, Infallible>>,
{
    type Output = Result<Response, Infallible>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let response = ready!(this.inner.poll(cx))?;
        let token = this.token.take();
        Poll::Ready(Ok(response.map(|inner| {
            Body::new(ConnectionBody {
                inner,
                _token: token,
            })
        })))
    }
}

struct ConnectionBody {
    inner: Body,
    // Declared last, so it is released after the body was destroyed.
    _token: Option<TaskTrackerToken>,
}

impl http_body::Body for ConnectionBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
#[path = "completion_tests.rs"]
mod tests;
