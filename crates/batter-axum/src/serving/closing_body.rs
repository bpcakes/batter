// The two bodies that tell the connection how far an exchange has got.
use super::state::Exchange;
use axum::body::{Body, Bytes};
use http_body::{Body as _, Frame, SizeHint};
use hyper::body::Incoming;
use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    task::{Context, Poll, ready},
};

// What became of a request's body: read to its end, still being read, given up.
#[derive(Default)]
pub(super) struct Mark(AtomicU8);

const WHOLE: u8 = 0;
const ARRIVING: u8 = 1;
const GIVEN_UP: u8 = 2;

impl Mark {
    pub(super) fn of(body: &Incoming) -> Arc<Self> {
        let whole = body.is_end_stream();
        Arc::new(Self(AtomicU8::new(if whole { WHOLE } else { ARRIVING })))
    }

    pub(super) fn is_whole(&self) -> bool {
        self.0.load(Ordering::Acquire) == WHOLE
    }

    pub(super) fn is_arriving(&self) -> bool {
        self.0.load(Ordering::Acquire) == ARRIVING
    }

    fn set(&self, to: u8) {
        self.0.store(to, Ordering::Release);
    }
}

// Ends for its reader once the message has. `Incoming` goes on after the last
// byte of a counted body, where it reports a connection closed meanwhile as a
// cut body, and does not say that trailers end one.
pub(super) struct Upload {
    inner: Incoming,
    mark: Arc<Mark>,
}

impl Upload {
    pub(super) fn new(inner: Incoming, mark: Arc<Mark>) -> Self {
        Self { inner, mark }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        if self.mark.is_arriving() {
            self.mark.set(GIVEN_UP);
        }
    }
}

impl http_body::Body for Upload {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        if !self.mark.is_arriving() {
            return Poll::Ready(None);
        }
        let frame = ready!(Pin::new(&mut self.inner).poll_frame(cx));
        match &frame {
            Some(Err(_)) => self.mark.set(GIVEN_UP),
            Some(Ok(part)) if !part.is_trailers() && !self.inner.is_end_stream() => {}
            _ => self.mark.set(WHOLE),
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.mark.is_whole()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

// Tells the connection when Hyper has taken all it will of an answer.
pub(super) struct Answer {
    inner: Body,
    exchange: Exchange,
}

impl Answer {
    pub(super) fn new(inner: Body, exchange: Exchange) -> Self {
        Self { inner, exchange }
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        self.exchange.encoded();
    }
}

impl http_body::Body for Answer {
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
