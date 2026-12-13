//! Offline retirement of legacy global startup-control jobs; never called during startup.
//! Stop old deployments and revoke restart authority first; prevents legacy sync/enqueue
//! but cannot prevent external SQL or administrative re-enabling.

mod driver;
mod readback;
mod report;
mod session;
pub use readback::readback;

pub use report::{
    CancellationFailure, DatabaseIdentity, DefinitionState, RetirementError, RetirementReport,
};

use batter::{
    cleanup::CleanupBudget,
    command::{Command, CommandFuture, CommandScope},
    operation::OperationContext,
};
use sqlx::postgres::PgConnectOptions;

/// Prepare owned finite retirement work on a dedicated maintenance connection without
/// acquiring resources yet. Fails if other clients or prepared transactions exist; publish
/// and retain the report before calling [`readback`] after cancellation.
///
/// ```no_run
/// # async fn example(options: sqlx::postgres::PgConnectOptions) -> Result<(), batter::BoxError> {
/// use batter::{cleanup::CleanupBudget, command::check_command, operation::OperationContext};
/// use batter_example_reference_service::retirement::{prepare, DatabaseIdentity};
/// use std::time::Duration;
/// let second = Duration::from_secs(1);
/// // Supply identity from the deployment's known target, not an unchecked URL.
/// let expected = DatabaseIdentity::new(123, 456)?;
/// let command = prepare(options, expected, batter::operation::OperationOwner::new(second * 30)?.into_context(),
///     CleanupBudget::new(second * 3, second * 3, second)?) .start();
/// let report = check_command(command.wait().await)?;
/// assert!(report.work.is_ok());
/// # Ok(()) }
/// ```
pub fn prepare(
    options: PgConnectOptions,
    expected: DatabaseIdentity,
    context: OperationContext,
    cleanup: CleanupBudget,
) -> Command<
    impl for<'a> FnOnce(&'a mut CommandScope) -> CommandFuture<'a, RetirementReport, RetirementError>
    + Send
    + 'static,
> {
    Command::new(context, cleanup, move |scope| {
        Box::pin(driver::run(scope, options, expected))
    })
}
