use crate::{Completion, unwind};
use axum::{
    body::{Body, Bytes, HttpBody},
    response::Response,
};
use http_body::{Frame, SizeHint};
use std::{
    cell::Cell,
    mem,
    pin::Pin,
    sync::Weak,
    task::{Context, Poll},
};

// Axum merges extensions by type. This key only requests a check so that
// copying or moving metadata cannot overwrite the identity in the body.
#[derive(Clone, Copy)]
pub(super) struct CheckReceipt;

struct Receipt {
    body: Body,
    completion: Option<Weak<Completion>>,
}

pub(super) fn mark(response: &mut Response, completion: &Weak<Completion>) {
    wrap(response, Some(completion.clone()));
    response.extensions_mut().insert(CheckReceipt);
}

pub(super) fn revoke(response: &mut Response) {
    response.extensions_mut().remove::<CheckReceipt>();
    // The body may have moved without its hint, which a later merge can restore.
    // Stop future probes here without querying application code during rendering.
    wrap(response, None);
}

fn wrap(response: &mut Response, completion: Option<Weak<Completion>>) {
    let body = mem::take(response.body_mut());
    *response.body_mut() = Body::new(Receipt { body, completion });
}

tokio::task_local! {
    static RECEIPT_OWNER: Cell<Option<Weak<Completion>>>;
}

pub(super) fn matches(response: &Response, completion: &Weak<Completion>) -> bool {
    if response.extensions().get::<CheckReceipt>().is_none() {
        return false;
    }
    // Axum erases the body type. Query it without polling a frame, and trust
    // the answer only if every intervening body wrapper returns normally.
    unwind::isolate(|| {
        RECEIPT_OWNER.sync_scope(Cell::new(None), || {
            let _ = response.body().is_end_stream();
            RECEIPT_OWNER
                .with(Cell::take)
                .is_some_and(|owner| owner.ptr_eq(completion))
        })
    })
    .unwrap_or(false)
}

impl HttpBody for Receipt {
    type Data = Bytes;
    type Error = axum::BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        Pin::new(&mut self.body)
            .poll_frame(cx)
            .map_err(axum::Error::into_inner)
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }

    fn is_end_stream(&self) -> bool {
        if RECEIPT_OWNER
            .try_with(|owner| owner.set(self.completion.clone()))
            .is_ok()
        {
            // HttpBody permits a conservative false. Leave the source untouched.
            return false;
        }
        self.body.is_end_stream()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;
    use std::{collections::VecDeque, future::poll_fn, io, sync::Arc};

    struct Source(VecDeque<Result<Frame<Bytes>, io::Error>>);

    impl HttpBody for Source {
        type Data = Bytes;
        type Error = io::Error;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
            Poll::Ready(self.0.pop_front())
        }

        fn size_hint(&self) -> SizeHint {
            let has_data = matches!(self.0.front(), Some(Ok(frame)) if frame.is_data());
            SizeHint::with_exact(u64::from(has_data))
        }

        fn is_end_stream(&self) -> bool {
            self.0.is_empty()
        }
    }

    async fn next(body: &mut Body) -> Result<Frame<Bytes>, axum::Error> {
        poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx))
            .await
            .expect("expected a frame")
    }

    #[tokio::test]
    async fn checking_ownership_leaves_the_source_and_its_error_type_intact() {
        let owner = Arc::new(Completion::default());
        let other = Arc::new(Completion::default());
        let mut trailers = HeaderMap::new();
        trailers.insert("x-result", "ok".parse().expect("valid header"));
        let source = Source(VecDeque::from([
            Ok(Frame::data(Bytes::from_static(b"x"))),
            Ok(Frame::trailers(trailers.clone())),
        ]));
        let mut response = Response::new(Body::new(source));
        mark(&mut response, &Arc::downgrade(&owner));
        assert!(!matches(&response, &Arc::downgrade(&other)));
        assert!(matches(&response, &Arc::downgrade(&owner)));
        revoke(&mut response);
        response.extensions_mut().insert(CheckReceipt);
        assert!(!matches(&response, &Arc::downgrade(&owner)));

        let mut body = response.into_body();
        assert!(!body.is_end_stream());
        assert_eq!(body.size_hint().exact(), Some(1));
        let data = next(&mut body).await.expect("data");
        assert_eq!(data.data_ref().expect("data frame"), "x");
        assert_eq!(body.size_hint().exact(), Some(0));
        let end = next(&mut body).await.expect("trailers");
        assert_eq!(end.trailers_ref(), Some(&trailers));
        assert!(body.is_end_stream());

        let source = Source(VecDeque::from([Err(io::Error::other("source error"))]));
        let mut response = Response::new(Body::new(source));
        mark(&mut response, &Arc::downgrade(&owner));
        let error = next(response.body_mut()).await.expect_err("source error");
        assert!(error.into_inner().is::<io::Error>());
    }
}
