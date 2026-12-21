use crate::{
    Archive, Change, ErrorClass, PooledStore, StoreError, Write, WriteOutcome,
    atomic::CommitFailure, errors::ErrorKind, prepared::Prepared, store::bounded,
};
use batter_flags_core::FlagKey;
use batter_sqlx::{
    PgOperationError, PgRollbackConfirmed, PgScopedSql, PgTransactionError,
    low_level::PgAtomicTransaction,
};
use sqlx::Row;
use tokio::time::Instant;

mod interrupt;
pub use interrupt::WriteInterrupt;

/// Maximum counter advance per write. After a restore, writes advance past live reports within
/// this window. Reports at or beyond the limit are ignored to bound the effect of an untrusted
/// version.
pub const MAX_VERSION_JUMP: i64 = 1_000_000;

/// Whether a write or a restore may flip a key a retained catalog declares
/// coordinated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlipPolicy {
    /// Refuse it with [`Refusal::CoordinatedFlip`](crate::Refusal::CoordinatedFlip),
    /// judged inside the write's transaction.
    RefuseCoordinated,
    /// Allow the change even though processes poll independently.
    AcceptRolling,
}

/// Whether to accept possible holds or unjudged catalogs when writing or restoring a flag.
/// Switch changes report new holds regardless of this policy. Archives skip the check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvariantPolicy {
    /// Refuse possible new holds and a continuing hold on the written flag.
    /// Also refuse if a Live or Silent declarer's catalog cannot be judged.
    RefuseUnmet,
    /// Accept those risks. Processes that find the relationship broken
    /// hold a flag at its declared base until the pair agrees.
    AcceptHeld,
}

/// Acceptance of coordinated flips and the effects of cross-flag invariants.
/// Neither check applies to archives.
///
/// ```
/// use batter_flags_postgres::{FlipPolicy, InvariantPolicy, WritePolicy};
///
/// let pair = WritePolicy {
///     invariants: InvariantPolicy::AcceptHeld,
///     ..WritePolicy::STRICT
/// };
/// assert_eq!(pair.flip, FlipPolicy::RefuseCoordinated);
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WritePolicy {
    /// A flip a retained catalog declares coordinated.
    pub flip: FlipPolicy,
    /// The hold and catalog checks on flag changes.
    pub invariants: InvariantPolicy,
}

impl WritePolicy {
    /// Refuse coordinated flips and apply [`InvariantPolicy::RefuseUnmet`] to flag changes.
    pub const STRICT: Self = Self {
        flip: FlipPolicy::RefuseCoordinated,
        invariants: InvariantPolicy::RefuseUnmet,
    };
    /// Refuse neither, as [`PooledStore::write`], `archive` and `restore` do.
    pub const ACCEPT_ALL: Self = Self {
        flip: FlipPolicy::AcceptRolling,
        invariants: InvariantPolicy::AcceptHeld,
    };
}

/// One audited mutation, for [`PooledStore::submit`].
#[derive(Clone, Debug)]
pub enum Request {
    /// `set`, `kill` or an explicit write.
    Write(Write),
    /// Archive an existing key.
    Archive(Archive),
    /// Restore an archived key.
    Restore(Archive),
}

impl Request {
    pub(crate) fn key(&self) -> &FlagKey {
        match self {
            Self::Write(w) => &w.key,
            Self::Archive(a) | Self::Restore(a) => &a.key,
        }
    }
    pub(crate) fn change(&self) -> &Change {
        match self {
            Self::Write(w) => &w.change,
            Self::Archive(a) | Self::Restore(a) => &a.change,
        }
    }
}

impl PooledStore {
    /// Applies the write policy inside one transaction. An interrupt before COMMIT leaves
    /// nothing written. Once submission starts, the store waits for the outcome. Dropping the
    /// sender never interrupts.
    pub async fn submit(
        &self,
        request: Request,
        policy: WritePolicy,
        deadline: Instant,
        interrupt: tokio::sync::oneshot::Receiver<()>,
    ) -> Result<WriteOutcome, StoreError> {
        self.submit_with_interrupt(
            request,
            policy,
            deadline,
            &mut WriteInterrupt::new(interrupt),
        )
        .await
    }

    /// Submit one write with an interrupt shared across the caller's command.
    /// The same signal can stop a subsequent read after commit settlement.
    ///
    /// ```no_run
    /// # async fn example(store: &batter_flags_postgres::PooledStore, request: batter_flags_postgres::Request, deadline: tokio::time::Instant, signal: &mut batter_flags_postgres::WriteInterrupt) -> Result<(), batter_flags_postgres::StoreError> {
    /// let outcome = store.submit_with_interrupt(request, batter_flags_postgres::WritePolicy::STRICT, deadline, signal).await?;
    /// # let _ = outcome;
    /// # Ok(()) }
    /// ```
    pub async fn submit_with_interrupt(
        &self,
        request: Request,
        policy: WritePolicy,
        deadline: Instant,
        interrupt: &mut WriteInterrupt,
    ) -> Result<WriteOutcome, StoreError> {
        self.mutate_until(request, policy, deadline, interrupt)
            .await
    }

    /// Writes once under the counter lock with [`WritePolicy::ACCEPT_ALL`].
    /// Use [`submit`](Self::submit) to select another policy, such as [`WritePolicy::STRICT`].
    /// No-ops and refusals acknowledge rollback.
    pub async fn write(&self, write: Write, deadline: Instant) -> Result<WriteOutcome, StoreError> {
        self.mutate(Request::Write(write), deadline).await
    }
    /// Archive an existing key only after all Live/Silent declarers disappear.
    /// Already archived or absent keys are unchanged; ordinary writes never restore.
    pub async fn archive(
        &self,
        archive: Archive,
        deadline: Instant,
    ) -> Result<WriteOutcome, StoreError> {
        self.mutate(Request::Archive(archive), deadline).await
    }
    /// Clear an existing key's archive marker after fleet/CAS validation.
    pub async fn restore(
        &self,
        restore: Archive,
        deadline: Instant,
    ) -> Result<WriteOutcome, StoreError> {
        self.mutate(Request::Restore(restore), deadline).await
    }
    async fn mutate(
        &self,
        mutation: Request,
        deadline: Instant,
    ) -> Result<WriteOutcome, StoreError> {
        self.mutate_until(
            mutation,
            WritePolicy::ACCEPT_ALL,
            deadline,
            &mut WriteInterrupt::never(),
        )
        .await
    }

    async fn mutate_until(
        &self,
        mutation: Request,
        policy: WritePolicy,
        deadline: Instant,
        interrupt: &mut WriteInterrupt,
    ) -> Result<WriteOutcome, StoreError> {
        let acquire_deadline = deadline.min(Instant::now() + self.timing.acquire);
        let birth = bounded(acquire_deadline, async {
            PgAtomicTransaction::begin(&self.pool)
                .await
                .map_err(StoreError::from)
        });
        let tx = tokio::select! {
            biased;
            () = interrupt.wait() => return Err(StoreError::classified(ErrorClass::Interrupted)),
            born = birth => born?,
        };
        let (tx, result) = tx
            .operation_until_or_interrupt(deadline, interrupt.wait(), async |sql| {
                self.prepare(sql, &mutation, policy, deadline).await
            })
            .await
            .map_err(|error| match error {
                PgOperationError::Interrupted(()) => {
                    StoreError::classified(ErrorClass::Interrupted)
                }
                PgOperationError::RecoveryInterrupted { application, .. } => RollbackFailure::both(
                    application,
                    StoreError::classified(ErrorClass::Interrupted),
                ),
                PgOperationError::Failed(error) => crate::atomic::scope_error(error),
            })?;
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                return match rollback(tx, deadline, interrupt).await {
                    Ok(_) => Err(error),
                    Err(cleanup) => Err(RollbackFailure::both(error, cleanup)),
                };
            }
        };
        let pending = match outcome {
            Prepared::Commit(pending) => pending,
            Prepared::Rollback(decision) => {
                let proof = rollback(tx, deadline, interrupt).await?;
                return Ok(decision.completed(proof));
            }
        };
        match tx
            .commit_until(deadline, interrupt.wait())
            .await
            .map_err(CommitFailure::from)
        {
            Ok(proof) => Ok(pending.committed(proof)),
            Err(CommitFailure::Certain(error)) => Err(error),
            Err(CommitFailure::Uncertain(cause)) => Ok(WriteOutcome::Uncertain {
                proposed_write_id: pending.write_id,
                cause,
            }),
        }
    }
    async fn prepare(
        &self,
        sql: &mut PgScopedSql<'_>,
        mutation: &Request,
        policy: WritePolicy,
        deadline: Instant,
    ) -> Result<Prepared, StoreError> {
        let [statement, lock, idle] = self.timing.settings(deadline)?;
        sqlx::query("SELECT set_config('statement_timeout',$1,true), set_config('lock_timeout',$2,true), set_config('idle_in_transaction_session_timeout',$3,true), set_config('batter_flags.actor',$4,true), set_config('batter_flags.reason',$5,true), set_config('batter_flags.guard',$6,true)")
            .bind(statement).bind(lock).bind(idle).bind(mutation.change().actor.as_str())
            .bind(mutation.change().reason.as_str()).bind(mutation.change().precondition.label())
            .execute(sql.executor()).await?;
        let row = sqlx::query(
            "SELECT version, schema_revision FROM flags.flag_control WHERE singleton FOR UPDATE",
        )
        .fetch_one(sql.executor())
        .await
        .map_err(crate::errors::missing_schema)?;
        let found: i32 = row.try_get("schema_revision")?;
        if found < crate::REQUIRED_SCHEMA_REVISION {
            return Err(StoreError::schema_behind(found));
        }
        let head: i64 = row.try_get("version")?;
        crate::load::version(head)?;
        #[cfg(test)]
        if let Some(pause) = &self.pause {
            pause.entered.notify_one();
            pause.release.notified().await;
        }
        super::validate::apply(sql, mutation, policy, head).await
    }
}

async fn rollback(
    tx: PgAtomicTransaction,
    deadline: Instant,
    interrupt: &mut WriteInterrupt,
) -> Result<PgRollbackConfirmed, StoreError> {
    tokio::select! {
        biased;
        () = interrupt.wait() => Err(StoreError::classified(ErrorClass::Interrupted)),
        result = bounded(deadline, async { tx.rollback().await.map_err(StoreError::from) }) => result,
    }
}

// Connection errors and unknown-completion SQLSTATEs cannot prove COMMIT was rejected.
pub(crate) fn known_commit_rejection(error: &PgTransactionError) -> bool {
    match error {
        PgTransactionError::Query(failure) => failure
            .native()
            .as_database_error()
            .and_then(|e| e.code())
            .is_some_and(|code| {
                !code.starts_with("08")
                    && !matches!(code.as_ref(), "40003" | "57P01" | "57P02" | "57P03")
            }),
        _ => false,
    }
}
/// Both failures retained when an operation and its rollback fail.
pub struct RollbackFailure {
    error: StoreError,
    cleanup: StoreError,
}
impl RollbackFailure {
    pub(crate) fn both(error: StoreError, cleanup: StoreError) -> StoreError {
        StoreError(ErrorKind::Other(Box::new(Self { error, cleanup })))
    }
    pub(crate) fn deadline(error: StoreError) -> StoreError {
        StoreError(ErrorKind::Other(Box::new(Self {
            error,
            cleanup: StoreError::classified(ErrorClass::Deadline),
        })))
    }
    /// Original operation failure.
    pub fn operation(&self) -> &StoreError {
        &self.error
    }
    /// Rollback failure.
    pub fn cleanup(&self) -> &StoreError {
        &self.cleanup
    }
}
impl std::fmt::Debug for RollbackFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("flags rollback failed after operation failure")
    }
}
impl std::fmt::Display for RollbackFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}
impl std::error::Error for RollbackFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}
