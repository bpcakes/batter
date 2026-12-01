use std::{
    future::{Future, poll_fn},
    pin::pin,
    task::Poll,
};
use tokio::time::{Instant, timeout_at};

/// Check the exact clock on each poll. The Tokio timer supplies the wakeup,
/// and work that crosses the deadline during its poll cannot supply evidence.
pub(crate) async fn before<T>(deadline: Instant, work: impl Future<Output = T>) -> Option<T> {
    let mut timed = pin!(timeout_at(deadline, work));
    poll_fn(|cx| {
        if Instant::now() >= deadline {
            return Poll::Ready(None);
        }
        let result = timed.as_mut().poll(cx);
        if Instant::now() >= deadline {
            Poll::Ready(None)
        } else {
            result.map(Result::ok)
        }
    })
    .await
}
