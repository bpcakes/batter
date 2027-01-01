use super::{Draining, ForcedCloseIo, completion::Connections, register_gated};
use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{HeaderValue, Request, header::CONNECTION},
    response::{IntoResponse, Response},
    serve::Listener,
};
use batter_core::{RegistrationError, registration::Registration};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

/// One-way HTTP/1 connection retirement notice, independent of lifecycle drain.
#[derive(Clone, Debug, Default)]
pub struct HttpClosing(CancellationToken);

impl HttpClosing {
    /// Retire connections after their current answer, leaving the listener running.
    pub fn begin(&self) {
        self.0.cancel();
    }

    /// Whether early connection retirement has begun.
    pub fn is_closing(&self) -> bool {
        self.0.is_cancelled()
    }
}

pub(crate) fn register<L: Listener<Addr: Clone + Sync + 'static>>(
    registration: Registration<'_>,
    name: &'static str,
    listener: L,
    router: Router,
    closing: HttpClosing,
) -> Result<(), RegistrationError> {
    register_gated(registration, name, move |gate, connections, draining| {
        serve(
            gate.listener(listener, connections.clone()),
            router.with_state(()),
            connections.clone(),
            draining,
            closing,
        )
    })
}

// A body may be gone while Hyper or TLS still has bytes buffered. Clear the
// in-flight marker only after the transport flushes the completed response.
#[derive(Clone)]
pub(super) struct ResponseProgress {
    notice: HttpClosing,
    sending: Arc<AtomicBool>,
    draining: Arc<AtomicBool>,
    bodies: Connections,
}

impl ResponseProgress {
    pub(super) fn pause_flush(&self) -> bool {
        if self.notice.is_closing() {
            return self.sending.load(Ordering::Acquire) && !self.draining.load(Ordering::Acquire);
        }
        if self.bodies.is_empty() {
            self.sending.store(false, Ordering::Release);
        }
        false
    }

    async fn retire(&self) {
        self.notice.0.cancelled().await;
        // An idle close races the peer's next request, which may be a POST.
        // Its next response will carry the close header instead.
        if !self.sending.load(Ordering::Acquire) {
            std::future::pending::<()>().await;
        }
    }
}

async fn serve<
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
    L: Listener<Io = ForcedCloseIo<I>, Addr: Clone + Sync + 'static>,
>(
    mut listener: L,
    router: Router,
    connections: Connections,
    mut draining: Draining,
    closing: HttpClosing,
) -> std::io::Result<()> {
    let stop = CancellationToken::new();
    let _stop_on_drop = stop.clone().drop_guard();
    loop {
        let (io, peer) = tokio::select! {
            biased;
            () = &mut draining => return Ok(()),
            accepted = listener.accept() => accepted,
        };
        let token = connections.token();
        let stopping = stop.clone();
        let notice = closing.clone();
        let app = router.clone();
        tokio::spawn(async move {
            // Keep the task tracked until both the service and transport are gone.
            let _completion = token;
            answer(io, peer, app, notice, stopping).await;
        });
    }
}

#[derive(Clone, Copy)]
pub(crate) struct NoUpgrade {
    connect: bool,
}

#[derive(Clone, Copy)]
struct Refused;

impl NoUpgrade {
    pub(crate) fn enforce(self, response: Response) -> Response {
        if response.status() == axum::http::StatusCode::SWITCHING_PROTOCOLS
            || (self.connect && response.status().is_success())
        {
            // Drop the protocol-specific headers and body. A refusal must
            // remain private even for a group that forbids referrers.
            let mut answer = axum::http::StatusCode::NOT_IMPLEMENTED.into_response();
            crate::browser::PrivateResponsePolicy::NoReferrer.apply(answer.headers_mut());
            answer.extensions_mut().insert(Refused);
            answer
        } else {
            response
        }
    }
}

async fn answer<I, A>(
    mut io: ForcedCloseIo<I>,
    peer: A,
    app: Router,
    notice: HttpClosing,
    stopping: CancellationToken,
) where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
    A: Clone + Send + Sync + 'static,
{
    let progress = ResponseProgress {
        notice: notice.clone(),
        sending: Arc::default(),
        draining: Arc::default(),
        bodies: Connections::new(),
    };
    io.watch_response(progress.clone());
    let service = service_fn(|request: Request<Incoming>| {
        let version = request.version();
        let policy = NoUpgrade {
            connect: request.method() == axum::http::Method::CONNECT,
        };
        let mut request = request.map(Body::new);
        request.extensions_mut().insert(ConnectInfo(peer.clone()));
        request.extensions_mut().insert(policy);
        let response = app.clone().oneshot(request);
        let notice = notice.clone();
        let progress = progress.clone();
        async move {
            // Never hand Hyper a switch, even for a response produced
            // outside the operational middleware by the router itself.
            let mut answer = policy.enforce(response.await?);
            if answer.extensions().get::<Refused>().is_some() || notice.is_closing() {
                // Hyper otherwise rewrites close to keep-alive when it
                // downgrades a response for an HTTP/1.0 keep-alive peer.
                if version == axum::http::Version::HTTP_10 {
                    *answer.version_mut() = version;
                }
                answer
                    .headers_mut()
                    .insert(CONNECTION, HeaderValue::from_static("close"));
            } else {
                progress.sending.store(true, Ordering::Release);
            }
            Ok::<_, std::convert::Infallible>(answer.map(|body| progress.bodies.track_body(body)))
        }
    });
    let connection = http1::Builder::new().serve_connection(TokioIo::new(io), service);
    tokio::pin!(connection);
    // Once headers have gone out, only the HTTP driver can prevent reuse
    // without tearing down the stream or losing buffered writes.
    tokio::select! {
        biased;
        () = stopping.cancelled() => {},
        () = progress.retire() => {},
        _ = &mut connection => return,
    }
    connection.as_mut().graceful_shutdown();
    progress.draining.store(true, Ordering::Release);
    let _ = connection.await;
}

#[cfg(test)]
#[path = "closing_tests.rs"]
mod tests;
