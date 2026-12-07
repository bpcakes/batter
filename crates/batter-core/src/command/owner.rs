use super::{CommandFailure, CommandReport, CommandSuccess};
use crate::{operation::OperationContext, scoped_dispatch::ScopedOutput};
use std::sync::Arc;
use tokio::task::JoinHandle;

/// Sole owner of a started command and exclusive recipient of its value via [`Self::finish`].
/// Dropping it requests work cancellation while registered cleanup still runs on the runtime.
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// use batter_core::{command::Command, cleanup::CleanupBudget, operation::OperationContext};
/// async fn discarded(context: OperationContext, cleanup: CleanupBudget) {
///     Command::new(context, cleanup, |_| Box::pin(async {
///         Ok::<_, std::convert::Infallible>(())
///     })).start_without_signals();
/// }
/// ```
///
/// ```compile_fail,E0599
/// use batter_core::{command::Command, cleanup::CleanupBudget, operation::OperationContext};
/// async fn observed(context: OperationContext, cleanup: CleanupBudget) {
///     let owner = Command::new(context, cleanup, |_| Box::pin(async {
///         Ok::<_, std::convert::Infallible>(())
///     })).start_without_signals();
///     let _ = owner.observer();
/// }
/// ```
#[must_use = "finish the command owner to receive its checked value; dropping it requests work cancellation"]
pub struct CommandOwner<T, E> {
    context: OperationContext,
    coordinator: JoinHandle<ScopedOutput<CommandReport<T, E>>>,
}

impl<T, E> CommandOwner<T, E> {
    pub(super) fn new(
        context: OperationContext,
        coordinator: JoinHandle<ScopedOutput<CommandReport<T, E>>>,
    ) -> Self {
        Self {
            context,
            coordinator,
        }
    }

    /// Request work cancellation before [`Self::finish`]; cleanup and parent context are unaffected.
    pub fn cancel(&self) {
        self.context.cancel();
    }

    /// Await completion, verify [`CommandReport::is_success`], and move out [`CommandSuccess`].
    /// Never panics; returns [`CommandFailure::Report`] on work/cleanup failure or
    /// [`CommandFailure::Coordinator`] on coordinator loss. Dropping requests cancellation.
    ///
    /// ```compile_fail,E0382
    /// # use batter_core::command::CommandOwner;
    /// async fn twice(owner: CommandOwner<u8, std::io::Error>) {
    ///     let _ = owner.finish().await;
    ///     let _ = owner.finish().await;
    /// }
    /// ```
    ///
    /// ```compile_fail,E0507
    /// # use batter_core::command::{CommandFailure, CommandOwner};
    /// async fn moved(owner: CommandOwner<String, std::io::Error>) -> Option<String> {
    ///     match owner.finish().await {
    ///         Ok(success) => Some(success.into_value()),
    ///         Err(CommandFailure::Report(report)) => report.work.ok(),
    ///         Err(CommandFailure::Coordinator(_)) => None,
    ///     }
    /// }
    /// ```
    pub async fn finish(mut self) -> Result<CommandSuccess<T>, CommandFailure<T, E>> {
        match (&mut self.coordinator).await {
            Ok(report) => report.into_inner().into_checked(),
            Err(error) => Err(CommandFailure::Coordinator(Arc::new(error))),
        }
    }
}

impl<T, E> Drop for CommandOwner<T, E> {
    fn drop(&mut self) {
        self.context.cancel();
    }
}
