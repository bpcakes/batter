use axum::{
    body::{Body, Bytes},
    extract::Request,
    response::Response,
    serve::{IncomingStream, Listener},
};
use http_body::{Frame, SizeHint};
use pin_project_lite::pin_project;
use std::{
    convert::Infallible,
    future::Future,
    pin::Pin,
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

    fn token(&self) -> TaskTrackerToken {
        self.0.token()
    }
}

#[derive(Clone)]
pub(super) struct Tracked<M> {
    inner: M,
    connections: Connections,
}

impl<'a, L, M> Service<IncomingStream<'a, L>> for Tracked<M>
where
    L: Listener,
    M: Service<IncomingStream<'a, L>, Error = Infallible>,
{
    type Response = ConnectionService<M::Response>;
    type Error = Infallible;
    type Future = Connecting<M::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, stream: IncomingStream<'a, L>) -> Self::Future {
        Connecting {
            inner: self.inner.call(stream),
            connections: self.connections.clone(),
        }
    }
}

pin_project! {
    pub(super) struct Connecting<F> {
        #[pin]
        inner: F,
        connections: Connections,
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
            token: this.connections.token(),
        }))
    }
}

// `_token` is declared last so it releases only after the service is dropped.
#[derive(Clone)]
pub(super) struct ConnectionService<S> {
    inner: S,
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
