use runlimit_core::{BatchDecision, Check, Decision, GcraPolicy, Observer, gcra};
use sqlx::{
    Row,
    migrate::Migrator,
    postgres::PgRow,
    types::chrono::{DateTime, Utc},
};

use crate::{
    BatchCheckError, CheckError, MaintenanceError, MigrateError, PostgresConfig,
    admission::{Admission, batch_decision, finalize, single_decision},
    base::{BundledHistory, PgLimiterBase},
    maintenance::Maintenance,
    pending::{Pending, PendingDenial, PendingQuotaDenial, authoritative_elapsed},
    protocol::{
        CAPACITY_SHARD_COUNT, HARD_MAX_ROWS_PER_SHARD, capacity_shard, shard_admits_new_row,
    },
    statements::gcra as sql,
    transaction::{self, BoundedConnection, ConnectionOutcome},
};

/// Opt-in GCRA migration SQL for strict host migrators. Set `search_path` to the target
/// [`crate::PostgresSchema`] followed by `pg_temp` before executing it.
pub const CREATE_RUNLIMIT_GCRA_SQL: &str =
    include_str!("../gcra-migrations/20260922000000_create_runlimit_gcra.sql");

/// Additive shard/expiry index SQL for bounded cleanup; apply after
/// [`CREATE_RUNLIMIT_GCRA_SQL`] under the same `search_path`.
pub const INDEX_RUNLIMIT_GCRA_SHARD_EXPIRY_SQL: &str =
    include_str!("../gcra-migrations/20260922000001_index_runlimit_gcra_shard_expiry.sql");

/// GCRA admission routine for strict host migrators. Apply after the shard expiry
/// index and grant execution to admission roles in the limiter schema.
pub const ADMIT_RUNLIMIT_GCRA_SQL: &str =
    include_str!("../gcra-migrations/20261215035145_runlimit_gcra_admit.sql");

/// Raw GCRA migrator with `SQLx` defaults. Set `search_path` to the target
/// [`crate::PostgresSchema`] followed by `pg_temp`. Prefer [`PostgresGcraLimiter::migrate`].
#[expect(
    clippy::disallowed_types,
    reason = "sqlx::migrate! embeds each migration as a sqlx::SqlStr"
)]
pub static GCRA_MIGRATOR: Migrator = sqlx::migrate!("./gcra-migrations");

/// Replica-safe `PostgreSQL` GCRA limiter using 256 persistent shards; expired slots
/// are freed via [`Self::cleanup_expired`]. Inspect [`CheckError::consumption`] on errors.
#[derive(Clone)]
pub struct PostgresGcraLimiter {
    base: PgLimiterBase<dyn Observer>,
}

crate::base::impl_limiter!(PostgresGcraLimiter, Observer, GcraPolicy);

impl PostgresGcraLimiter {
    /// Applies only GCRA migrations on a connection pinned to [`crate::PostgresSchema`] and closes it.
    /// Every migrator sharing `SQLx` history must ignore unrelated versions.
    ///
    /// # Errors
    ///
    /// Returns [`MigrateError::InvalidSchema`] or [`MigrateError::Migration`].
    pub async fn migrate(&self) -> Result<(), MigrateError> {
        self.base.migrate(BundledHistory::Gcra).await
    }

    /// Checks and consumes one GCRA quota. A denial is `Ok` and consumes nothing; enforce the
    /// [`Decision`].
    ///
    /// # Errors
    /// If the configured [`crate::PostgresAdmissionLimit`] is full, the check returns
    /// [`CheckError::Overloaded`] before requesting a pool connection and consumes no quota.
    /// For database errors, [`CheckError::consumption`] reports whether quota may have been consumed.
    pub async fn check(&self, check: &Check<'_, GcraPolicy>) -> Result<Decision, CheckError> {
        self.base
            .observed_check(check, || {
                self.run(std::slice::from_ref(check), single_decision)
            })
            .await
    }

    /// Atomically consumes a validated nonempty batch in input order; shadow-denied batches
    /// consume nothing. Rejects mixed modes and duplicate keys before acquiring a connection.
    /// A denial is `Ok`; inspect the [`BatchDecision`].
    ///
    /// # Errors
    /// Invalid batches return [`BatchCheckError::InvalidBatch`] without consuming quota.
    /// [`BatchCheckError::Check`] wraps database errors or [`CheckError::Overloaded`].
    /// Overload occurs locally before pool acquisition and consumes no quota.
    pub async fn check_all(
        &self,
        checks: &[Check<'_, GcraPolicy>],
    ) -> Result<BatchDecision, BatchCheckError> {
        self.base
            .observed_batch(checks, || {
                self.run(checks, |admission| batch_decision(checks.len(), admission))
            })
            .await
    }

    async fn run<D>(
        &self,
        checks: &[Check<'_, GcraPolicy>],
        build: impl FnOnce(Admission) -> Result<D, CheckError>,
    ) -> Result<D, CheckError> {
        let mut connection = self.base.check_connection().await?;
        let result = run_transaction(&mut connection, checks, self.base.config(), build).await;
        connection.finish(result)
    }

    /// Removes up to `maximum_rows` expired counters, skipping busy shards (no-op if zero).
    ///
    /// # Errors
    ///
    /// An uncertain commit error may still have deleted rows.
    pub async fn cleanup_expired(&self, maximum_rows: u32) -> Result<u64, MaintenanceError> {
        self.base
            .observed_cleanup(maximum_rows, Maintenance::Gcra)
            .await
    }
}

type Failure = ConnectionOutcome<CheckError>;

fn invariant(detail: &'static str) -> Failure {
    ConnectionOutcome::Reusable(CheckError::storage_invariant(detail))
}

fn field<'r, T: sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>>(
    row: &'r PgRow,
    name: &str,
) -> Result<T, Failure> {
    row.try_get(name).map_err(|error| {
        ConnectionOutcome::Reusable(CheckError::storage_decode_invariant(
            "invalid GCRA database response",
            error,
        ))
    })
}

async fn run_transaction<D>(
    connection: &mut BoundedConnection<transaction::Check>,
    checks: &[Check<'_, GcraPolicy>],
    config: PostgresConfig,
    build: impl FnOnce(Admission) -> Result<D, CheckError>,
) -> Result<ConnectionOutcome<D>, Failure> {
    let mut transaction = connection.begin().await?;
    let mut fingerprints = Vec::with_capacity(checks.len());
    let mut subjects = Vec::with_capacity(checks.len());
    let mut quotas = Vec::with_capacity(checks.len());
    let mut periods = Vec::with_capacity(checks.len());
    let mut costs = Vec::with_capacity(checks.len());
    let mut capacities = Vec::with_capacity(checks.len());
    for check in checks {
        fingerprints.push(check.counter_key().fingerprint().as_bytes().to_vec());
        subjects.push(check.subject().as_bytes().to_vec());
        quotas.push(check.policy().quota().get_i64());
        periods.push(check.policy().period().millis_i64());
        costs.push(check.cost_i64());
        capacities.push(check.policy().burst_capacity().get_i64());
    }
    let maximum = config.maximum_rows_per_shard();
    let rows = transaction
        .gcra_admission(
            sql::ADMIT
                .query()
                .bind(fingerprints)
                .bind(subjects)
                .bind(quotas)
                .bind(periods)
                .bind(costs)
                .bind(capacities)
                .bind(i64::from(maximum)),
        )
        .await?;
    let first = rows
        .first()
        .ok_or_else(|| invariant("GCRA capacity ledger is missing a shard"))?;
    // The watermark clamps evaluation only; elapsed time uses the real sample.
    let database_now: DateTime<Utc> = field(first, "database_now")?;
    let response_now: DateTime<Utc> = field(first, "response_now")?;
    let mut now = database_now.timestamp_millis();
    let mut stored_rows = [0_u64; CAPACITY_SHARD_COUNT];
    for (row, check) in rows.iter().zip(checks) {
        let expected = capacity_shard(check.counter_key());
        let shard: i16 = field(row, "shard")?;
        let count: i64 = field(row, "shard_row_count")?;
        let observed: i64 = field(row, "shard_observed_at_ms")?;
        let count = u64::try_from(count)
            .ok()
            .filter(|count| *count <= u64::from(HARD_MAX_ROWS_PER_SHARD));
        match count {
            Some(count) if shard == i16::from(expected) && observed >= 0 => {
                stored_rows[usize::from(expected)] = count;
            }
            _ => return Err(invariant("invalid GCRA capacity ledger")),
        }
        now = now.max(observed);
    }
    let now = u128::try_from(now).map_err(|_| invariant("negative GCRA database time"))?;
    let pending = evaluate(checks, &rows, &stored_rows, maximum, now)?;
    if matches!(pending, Pending::Allowed(_)) {
        if !field::<bool>(first, "counters_complete")? {
            return Err(invariant("GCRA upsert count disagrees with the batch"));
        }
        if !field::<bool>(first, "watermarks_complete")? {
            return Err(invariant("GCRA watermark count disagrees with the shards"));
        }
    }
    verify_transition(&pending, &rows)?;
    finalize(
        transaction,
        pending,
        authoritative_elapsed(database_now, response_now),
        build,
    )
    .await
}

fn verify_transition(
    pending: &Pending<gcra::PendingAllowance>,
    rows: &[PgRow],
) -> Result<(), Failure> {
    for (index, row) in rows.iter().enumerate() {
        let tat: Option<&str> = field(row, "written_tat")?;
        let expiry: Option<i64> = field(row, "written_expiry")?;
        match (pending, tat, expiry) {
            (Pending::Denied { .. }, None, None) => {}
            (Pending::Allowed(allowances), Some(tat), Some(expiry))
                if tat.parse::<u128>().ok() == Some(allowances[index].tat_scaled)
                    && u128::try_from(expiry).ok() == Some(allowances[index].expires_at_millis) => {
            }
            _ => return Err(invariant("GCRA admission disagrees with its evaluation")),
        }
    }
    Ok(())
}

fn evaluate(
    checks: &[Check<'_, GcraPolicy>],
    rows: &[PgRow],
    stored_rows: &[u64; CAPACITY_SHARD_COUNT],
    maximum: u32,
    now: u128,
) -> Result<Pending<gcra::PendingAllowance>, Failure> {
    if rows.len() != checks.len() {
        return Err(invariant("GCRA preflight count disagrees with the batch"));
    }
    let mut pending_rows = [0_u32; CAPACITY_SHARD_COUNT];
    let mut pending = Vec::with_capacity(checks.len());
    let mut denial = None;
    for (index, (check, row)) in checks.iter().zip(rows).enumerate() {
        let returned_index: i64 = field(row, "input_index")?;
        if usize::try_from(returned_index).ok() != Some(index) {
            return Err(invariant("GCRA preflight changed input order"));
        }
        let tat: Option<String> = field(row, "tat_scaled")?;
        let expires: Option<i64> = field(row, "expires_at_ms")?;
        let stored = match (tat, expires.map(u64::try_from)) {
            (None, None) => None,
            (Some(tat), Some(Ok(expires))) => Some((
                tat.parse::<u128>()
                    .map_err(|_| invariant("invalid GCRA theoretical arrival time"))?,
                u128::from(expires),
            )),
            _ => return Err(invariant("inconsistent GCRA stored counter")),
        };
        if let Some((tat, expires)) = stored
            && tat.div_ceil(u128::from(check.policy().quota().get())) != expires
        {
            return Err(invariant(
                "GCRA expiry disagrees with theoretical arrival time",
            ));
        }
        let active_tat = stored
            .filter(|(_, expires)| *expires > now)
            .map(|(tat, _)| tat);
        let evaluated = gcra::evaluate(check, now, active_tat)
            .map_err(|_| invariant("GCRA arithmetic exceeded exact range"))?;
        match evaluated {
            gcra::Evaluation::Denied(quota) => {
                denial.get_or_insert((
                    index,
                    PendingDenial::Quota(PendingQuotaDenial {
                        limit: quota.capacity(),
                        retry_from_sample: quota.retry_after().duration(),
                    }),
                ));
            }
            gcra::Evaluation::Allowed(allowance) => {
                if stored.is_none() {
                    let shard = usize::from(capacity_shard(check.counter_key()));
                    if !shard_admits_new_row(stored_rows[shard], pending_rows[shard], maximum) {
                        denial.get_or_insert((index, PendingDenial::StorageCapacity));
                    }
                    pending_rows[shard] += 1;
                }
                pending.push(allowance);
            }
        }
    }
    Ok(match denial {
        Some((index, denial)) => Pending::Denied {
            index,
            denial,
            mode: checks[index].policy().quota_mode(),
        },
        None => Pending::Allowed(pending),
    })
}
