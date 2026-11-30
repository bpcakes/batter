use super::scope::ScopeSavepoint;
use super::{Classified, Lost, PgAtomicTransaction, PgRollbackConfirmed, PgScopedSql, Unconfirmed};
use crate::PgTransactionError;

#[allow(
    clippy::large_enum_variant,
    reason = "keep the already-owned transaction inline instead of allocating on every successful fast operation"
)]
pub(crate) enum FastOperation<T, E> {
    Continue(PgAtomicTransaction, T),
    Rejected(PgRollbackConfirmed, E),
}

impl PgAtomicTransaction {
    // One guard at birth, not one per operation. A failed transaction cannot
    // answer the XID query; rolling back this guard restores that capability
    // without accepting a replacement transaction as the original one.
    pub(crate) async fn begin_fast_guard(&mut self) -> Result<ScopeSavepoint, PgTransactionError> {
        ScopeSavepoint::begin(self.lease.connection_mut()).await
    }

    pub(crate) async fn fast_operation<T, E>(
        mut self,
        guard: &ScopeSavepoint,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<T, E>,
    ) -> Result<FastOperation<T, E>, Lost<E>> {
        if self.profile.is_some() {
            self.validate().await?;
        }
        let result = work(&mut PgScopedSql {
            connection: self.lease.connection_mut(),
        })
        .await;
        let unconfirmed = Unconfirmed::new(self, guard);
        match result {
            Ok(value) => {
                let owner = unconfirmed.confirm().await.map_err(Lost::transaction)?;
                Ok(FastOperation::Continue(owner, value))
            }
            Err(application) => {
                let rollback = match unconfirmed.recover().await {
                    // The guard identified the original transaction after the
                    // body's last statement: the variant decides from here.
                    Ok(owner) => owner.rollback().await.map_err(Classified::by_variant),
                    Err(probed) => Err(probed),
                };
                match rollback {
                    Ok(confirmed) => Ok(FastOperation::Rejected(confirmed, application)),
                    Err(recovery) => Err(Lost::recovery(application, recovery)),
                }
            }
        }
    }
}
