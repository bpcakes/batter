//! One poll of an owned body's source: the bounds around it, what each
//! answer means for the body, and the wait a pending answer leaves.

use super::{BodyEnd, OwnedBody, Source};
use axum::body::{Bytes, HttpBody};
use http_body::Frame;
use std::{
    pin::Pin,
    task::{Context, Poll},
};
use tokio::time::Instant;

impl OwnedBody {
    /// One poll of a body that has not ended.
    pub(super) fn poll_source(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let this = self;
        let live = this.live_mut();
        match live.source {
            Source::Refused(_) => return this.interrupt(BodyEnd::Cancelled),
            Source::Streaming(_) => {}
            _ => unreachable!("poll_source requires an owned source"),
        }
        // A source that is always ready must not outrun its bounds, and one
        // that became ready after its armed wait expired is not accepted.
        if let Some(end) = live.overdue(None) {
            return this.interrupt(end);
        }
        // A wait for the next frame starts with the poll that first asks for
        // it, so synchronous work the source does in that poll counts too.
        let asked = live.wake.is_none().then(Instant::now);
        let Source::Streaming(inner) = &mut live.source else {
            unreachable!("checked above");
        };
        // The source's poll is application code; see `application`.
        let poll = || {
            let _entered = live.context.as_ref().map(tracing::Span::enter);
            Pin::new(inner).poll_frame(cx)
        };
        let polled = tracing::dispatcher::with_default(&live.dispatch, poll);
        // Nor is a frame, end or error the source returned from a poll that
        // outlasted a bound: the check above ran before that poll started, and
        // the bound, not the source, then ended the body.
        let overdue = if polled.is_ready() {
            live.overdue(asked)
        } else {
            None
        };
        if let Some(end) = overdue {
            return match polled {
                Poll::Ready(Some(Ok(frame))) => this.reject_frame(end, frame),
                Poll::Ready(Some(Err(error))) => this.reject(end, [error]),
                Poll::Ready(None) => this.interrupt(end),
                Poll::Pending => unreachable!("only ready answers are checked here"),
            };
        }
        match polled {
            // Hyper discards an empty data frame and polls again at once,
            // without yielding, so one is no progress: it neither restarts the
            // idle wait nor reaches the transport, and the task yields. A final
            // empty frame ends the message at once, as Hyper ends it; the end
            // is asked only after the frame is destroyed under protection.
            Poll::Ready(Some(Ok(frame))) if frame.data_ref().is_some_and(Bytes::is_empty) => {
                live.discard(frame);
                // The frame's destructor and the end query are application
                // code as well, and either can outlast a bound the checks
                // around the poll found unexpired. An expired body asks its
                // source nothing more, so each is checked before the next.
                if let Some(end) = live.overdue(asked) {
                    return this.interrupt(end);
                }
                let ended = live.query_source(HttpBody::is_end_stream);
                if let Some(end) = live.overdue(asked) {
                    return this.interrupt(end);
                }
                if ended {
                    let end = live.yielded_end();
                    this.finish(end);
                    return Poll::Ready(None);
                }
                if let Some(end) = live.wait(cx, asked) {
                    return this.interrupt(end);
                }
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            Poll::Ready(Some(Ok(frame))) => this.yield_frame(frame, asked),
            Poll::Ready(Some(Err(error))) => this.reject(BodyEnd::Failed, [error]),
            Poll::Ready(None) => {
                let end = live.yielded_end();
                this.finish(end);
                Poll::Ready(None)
            }
            Poll::Pending => match live.wait(cx, asked) {
                Some(end) => this.interrupt(end),
                None => Poll::Pending,
            },
        }
    }
}
