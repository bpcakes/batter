use crate::{ServingStore, StoreError, ValidationError};
use tokio::time::Instant;

/// The most rows one prune deletes from each table, 1 to 10 000.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PruneLimit(i64);

impl PruneLimit {
    /// Validates `rows`.
    pub fn new(rows: u16) -> Result<Self, ValidationError> {
        match rows {
            1..=10_000 => Ok(Self(i64::from(rows))),
            _ => Err(ValidationError),
        }
    }
}

/// What one prune deleted.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Pruned {
    /// Process rows whose expiry is older than their own retention.
    pub processes: u64,
    /// Catalogs with no process rows and no heartbeat for 30 days.
    /// Their entries go with them.
    pub catalogs: u64,
}

impl ServingStore {
    /// Deletes up to `limit` due process rows, then up to `limit` unreferenced catalogs in one
    /// transaction. Skips locked rows and honors each row’s retention period after expiry.
    pub async fn prune(&self, limit: PruneLimit, deadline: Instant) -> Result<Pruned, StoreError> {
        self.atomically(deadline, async |sql| {
            // The daily catalog sample can predate the final heartbeat. Each batch must
            // preserve that evidence even if another batch retires an older process later.
            let processes = sqlx::query(
                "WITH due AS MATERIALIZED (
                    SELECT p.process_id, p.manifest_digest, p.last_seen_at
                    FROM flags.flag_processes p
                    JOIN flags.flag_catalogs c ON c.manifest_digest = p.manifest_digest
                    WHERE p.expires_at < clock_timestamp() - p.retention_seconds * interval '1 second'
                    ORDER BY p.expires_at, p.process_id LIMIT $1
                    FOR UPDATE OF p SKIP LOCKED FOR NO KEY UPDATE OF c SKIP LOCKED
                ), remembered AS (
                    UPDATE flags.flag_catalogs c SET last_referenced_at = d.latest
                    FROM (SELECT manifest_digest, max(last_seen_at) AS latest
                          FROM due GROUP BY manifest_digest) d
                    WHERE c.manifest_digest = d.manifest_digest AND c.last_referenced_at < d.latest
                )
                DELETE FROM flags.flag_processes p USING due WHERE p.process_id = due.process_id",
            )
            .bind(limit.0)
            .execute(sql.executor())
            .await?
            .rows_affected();
            let catalogs = sqlx::query("DELETE FROM flags.flag_catalogs WHERE manifest_digest IN (SELECT c.manifest_digest FROM flags.flag_catalogs c WHERE c.last_referenced_at < clock_timestamp() - interval '30 days' AND NOT EXISTS (SELECT FROM flags.flag_processes p WHERE p.manifest_digest = c.manifest_digest) ORDER BY c.last_referenced_at LIMIT $1 FOR UPDATE SKIP LOCKED)")
                .bind(limit.0).execute(sql.executor()).await?.rows_affected();
            Ok(Pruned { processes, catalogs })
        })
        .await
    }
}
