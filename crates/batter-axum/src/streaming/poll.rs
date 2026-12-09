use super::{BodyEnd, OwnedBody, Source, WaitingFor, yielded::ReadyAnswer};
use axum::body::{Bytes, HttpBody};
use http_body::Frame;
use std::{
    pin::Pin,
    task::{Context, Poll},
};

impl OwnedBody {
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
        let idle_deadline = live.idle_deadline();
        if let Some(end) = live.overdue(idle_deadline) {
            return this.interrupt(end);
        }
        if let Some(wake) = &mut live.wake {
            let retry = tracing::dispatcher::with_default(&live.dispatch, || {
                wake.bind_current_runtime();
                wake.retry_ready(cx)
            });
            if let Some(end) = live.overdue(idle_deadline) {
                return this.interrupt(end);
            }
            match retry {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(end)) => return this.interrupt(end),
                Poll::Ready(Ok(())) => {}
            }
        }
        let Source::Streaming(inner) = &mut live.source else {
            unreachable!("checked above");
        };
        let poll = || {
            let _entered = live.source_span.enter();
            Pin::new(inner).poll_frame(cx)
        };
        let polled = tracing::dispatcher::with_default(&live.dispatch, poll);
        if let Some(end) = live.overdue(idle_deadline) {
            return match polled {
                Poll::Ready(Some(Ok(frame))) => this.reject_frame(end, frame),
                Poll::Ready(Some(Err(error))) => this.reject(end, [error]),
                Poll::Ready(None) | Poll::Pending => this.interrupt(end),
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
                if let Some(end) = live.overdue(idle_deadline) {
                    return this.interrupt(end);
                }
                let ended = live.query_source(HttpBody::is_end_stream);
                if ended {
                    return this.commit_answer(ReadyAnswer::Eof, idle_deadline);
                }
                if let Some(end) = live.overdue(idle_deadline) {
                    return this.interrupt(end);
                }
                match live.wait(cx, idle_deadline, WaitingFor::AfterEmpty) {
                    Some(end) => this.interrupt(end),
                    None => Poll::Pending,
                }
            }
            Poll::Ready(Some(Ok(frame))) => this.yield_frame(frame, idle_deadline),
            Poll::Ready(Some(Err(error))) => {
                this.commit_answer(ReadyAnswer::Failed(error), idle_deadline)
            }
            Poll::Ready(None) => this.commit_answer(ReadyAnswer::Eof, idle_deadline),
            Poll::Pending => match live.wait(cx, idle_deadline, WaitingFor::Source) {
                Some(end) => this.interrupt(end),
                None => Poll::Pending,
            },
        }
    }
}
