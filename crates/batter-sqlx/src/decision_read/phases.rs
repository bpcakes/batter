//! The handoff from a retiring checkout to a decision statement.
use super::{Native, OperationContext, Stop};
use std::{future::Future, pin::pin, task::Poll};

pub(super) async fn run<Lease, T>(
    scope: &OperationContext,
    acquisition: impl Future<Output = Result<Lease, Native>>,
    statement: impl AsyncFnOnce(Lease) -> Result<T, Native>,
) -> Result<T, Stop> {
    let lease = checked(scope, acquisition).await?;
    checked(scope, statement(lease)).await
}

// Gate each phase independently, including when both are polled in one turn.
async fn checked<T>(
    scope: &OperationContext,
    work: impl Future<Output = Result<T, Native>>,
) -> Result<T, Stop> {
    let mut work = pin!(work);
    std::future::poll_fn(|cx| match scope.check() {
        Err(reason) => Poll::Ready(Err(Stop::Interrupted(reason))),
        Ok(()) => work.as_mut().poll(cx).map_err(Stop::Failed),
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use batter_core::operation::{Interruption, OperationOwner};
    use std::{cell::Cell, time::Duration};

    #[tokio::test]
    async fn cancellation_in_final_acquisition_poll_retires_without_dispatch() {
        struct Lease<'a>(&'a Cell<bool>);
        impl Drop for Lease<'_> {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }

        let retired = Cell::new(false);
        let owner = OperationOwner::new(Duration::from_secs(30)).expect("valid budget");
        let result = run(
            owner.context(),
            async {
                owner.cancel();
                Ok(Lease(&retired))
            },
            async |_lease| -> Result<(), Native> {
                panic!("dispatched after interruption during checkout")
            },
        )
        .await;
        assert!(
            matches!(result, Err(Stop::Interrupted(Interruption::Cancelled))),
            "refused before dispatch"
        );
        assert!(
            retired.get(),
            "the acquired lease was dropped in the same poll"
        );
    }
}
