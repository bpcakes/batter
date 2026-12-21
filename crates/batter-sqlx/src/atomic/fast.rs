use super::scope::{
    ScopeSavepoint, check_transaction_row, transaction_validate_sql, validate_and_follow,
};
use super::{PgAtomicTransaction, PgRollbackConfirmed, PgScopeFailure, PgScopedSql};

#[allow(
    clippy::large_enum_variant,
    reason = "keep the already-owned transaction inline instead of allocating on every successful fast operation"
)]
pub(crate) enum FastOperation<T, E> {
    Continue(PgAtomicTransaction, T),
    Rejected(PgRollbackConfirmed, E),
}

impl PgAtomicTransaction {
    pub(crate) async fn fast_operation<T, E>(
        mut self,
        guard: &ScopeSavepoint,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<T, E>,
    ) -> Result<FastOperation<T, E>, PgScopeFailure<E>> {
        if self.profile.is_some() {
            self.validate().await?;
        }
        match work(&mut PgScopedSql {
            connection: self.lease.connection_mut(),
        })
        .await
        {
            Ok(value) => {
                self.validate().await?;
                Ok(FastOperation::Continue(self, value))
            }
            Err(application) => {
                let profile = self.profile.as_deref();
                let sql = format!(
                    "ROLLBACK TO SAVEPOINT {sp}; RELEASE SAVEPOINT {sp}; {}; ROLLBACK",
                    transaction_validate_sql(profile),
                    sp = guard.name()
                );
                // Work SQL ran since the last check; validate continuity and
                // profile state before acknowledging rollback.
                match validate_and_follow(self.lease.connection_mut(), sql, |row| {
                    check_transaction_row(row, &self.xid, profile)
                })
                .await
                {
                    Ok(()) => Ok(FastOperation::Rejected(
                        PgRollbackConfirmed(()),
                        application,
                    )),
                    Err(recovery) => Err(PgScopeFailure::Recovery {
                        application,
                        recovery: recovery.into(),
                    }),
                }
            }
        }
    }
}
