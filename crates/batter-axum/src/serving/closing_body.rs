// The two bodies that tell the connection how far an exchange has got.
use super::state::Exchange;
use axum::{
    body::{Body, Bytes},
    http::header::{CONTENT_LENGTH, TRANSFER_ENCODING},
    response::Response,
};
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
    // What is still to come of a length Hyper frames the answer by.
    left: Option<u64>,
    exchange: Exchange,
}

impl Answer {
    // An answer framed by its length ends with its last byte. Hyper has encoded
    // it whole then, but keeps a body that does not say it has ended until its
    // next write, and can parse what follows the request meanwhile.
    pub(super) fn wrap(answer: Response, exchange: Exchange) -> Response {
        let declared = answer.headers().get(CONTENT_LENGTH);
        let declared = declared.and_then(|value| value.to_str().ok()?.parse().ok());
        // A named transfer encoding is framed in chunks, which end with the body.
        let chunked = answer.headers().contains_key(TRANSFER_ENCODING);
        answer.map(|inner| {
            // Hyper's own order: what the body knows, else what the head says.
            let left = inner.size_hint().exact().or(declared).filter(|_| !chunked);
            Body::new(Self {
                inner,
                left,
                exchange,
            })
        })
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
        let frame = ready!(Pin::new(&mut self.inner).poll_frame(cx));
        if let Some(Ok(part)) = &frame
            && let Some(data) = part.data_ref()
        {
            let taken = data.len() as u64;
            self.left = self.left.map(|left| left.saturating_sub(taken));
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.left == Some(0) || self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}
