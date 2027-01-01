// The two bodies that tell the connection how far an exchange has got.
use super::state::{Exchanges, Received};
use axum::body::{Body, Bytes};
use http_body::{Body as _, Frame, SizeHint};
use hyper::body::Incoming;
use std::{
    pin::Pin,
    task::{Context, Poll, ready},
};

#[derive(Clone, Copy, PartialEq)]
enum Progress {
    Open,
    Done,
    Failed,
}

// Ends for its reader once the message has. `Incoming` goes on after the last
// byte of a counted body, where it reports a connection closed meanwhile as a
// cut body, and does not say that trailers end one.
pub(super) struct Upload {
    inner: Incoming,
    request: u64,
    progress: Progress,
    exchanges: Exchanges,
}

impl Upload {
    pub(super) fn new(inner: Incoming, request: u64, exchanges: Exchanges) -> Self {
        let progress = if inner.is_end_stream() {
            Progress::Done
        } else {
            Progress::Open
        };
        Self {
            inner,
            request,
            progress,
            exchanges,
        }
    }

    fn end(&mut self, progress: Progress) {
        self.progress = progress;
        let received = if progress == Progress::Done {
            Received::Whole
        } else {
            Received::Abandoned
        };
        self.exchanges.upload_ended(self.request, received);
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        if self.progress == Progress::Open {
            self.end(Progress::Failed);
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
        if self.progress != Progress::Open {
            return Poll::Ready(None);
        }
        let frame = ready!(Pin::new(&mut self.inner).poll_frame(cx));
        match &frame {
            Some(Err(_)) => self.end(Progress::Failed),
            Some(Ok(part)) if part.is_trailers() || self.inner.is_end_stream() => {
                self.end(Progress::Done);
            }
            Some(Ok(_)) => {}
            None => self.end(Progress::Done),
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.progress == Progress::Done
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

// Tells the connection when Hyper has let go of an answer body.
pub(super) struct Answer {
    inner: Body,
    exchanges: Exchanges,
}

impl Answer {
    pub(super) fn new(inner: Body, exchanges: Exchanges) -> Self {
        Self { inner, exchanges }
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        self.exchanges.answer_dropped();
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
