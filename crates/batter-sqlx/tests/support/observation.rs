use std::future::Future;
use tokio::time::{Instant, timeout_at};

/// Tokio may poll ready work before its timer. An observation counts only if
/// the caller can take its value before the absolute deadline.
pub(crate) async fn before<T>(deadline: Instant, work: impl Future<Output = T>) -> Option<T> {
    if Instant::now() >= deadline {
        return None;
    }
    let value = timeout_at(deadline, work).await.ok()?;
    (Instant::now() < deadline).then_some(value)
}
