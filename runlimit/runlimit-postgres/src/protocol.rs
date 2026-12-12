use std::time::Duration;

use runlimit_core::CounterKey;
use sha2::{Digest, Sha256};
use sqlx::Error;
use tokio::time::Instant;

const ADVISORY_LOCK_DOMAIN: &[u8] = b"runlimit/postgres-advisory-lock/v1\0";
// Persistent cross-replica advisory-lock namespace; never change in place.
pub(crate) const ATTEMPT_LOCK_NAMESPACE: i32 = 0x524c_4154;
pub(crate) const SERVER_TIMEOUT_GRACE: Duration = Duration::from_millis(25);
const MAX_SERVER_TIMEOUT_GRACE: Duration = Duration::from_millis(100);
const MAX_LOCK_TIMEOUT_HEADROOM: Duration = Duration::from_millis(50);
/// Number of stable capacity shards used by `PostgreSQL` storage.
///
/// The shard derivation is a persistent cross-replica protocol and this value
/// must not change in place.
pub const CAPACITY_SHARD_COUNT: usize = 256;

/// Database-enforced maximum number of fixed-window rows in one capacity
/// shard.
///
/// The additive cardinality migration enforces this ceiling independently of
/// the runtime configuration, including for replicas running older code.
pub const HARD_MAX_ROWS_PER_SHARD: u32 = 65_536;

// Keep `55P03` (`lock_not_available`) out of `TimedOutBeforeCommit` so its
// native `sqlx::Error` stays inspectable via `source()`.
pub(crate) fn is_server_timeout(error: &Error) -> bool {
    let sqlx::Error::Database(database_error) = error else {
        return false;
    };
    matches!(database_error.code().as_deref(), Some("57014"))
}

// PostgreSQL treats 0 as disabled, so both keep a 1 ms floor; statement_timeout
// leaves client-deadline grace and lock_timeout leaves pre-lock headroom below
// statement_timeout so lock contention surfaces as 55P03 rather than 57014.
pub(crate) fn remaining_server_timeout_settings(deadline: Instant) -> Option<(String, String)> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())?;
    let remaining_millis = remaining.as_millis();
    let statement_grace = (remaining_millis / 10).clamp(
        SERVER_TIMEOUT_GRACE.as_millis(),
        MAX_SERVER_TIMEOUT_GRACE.as_millis(),
    );
    let statement_millis = remaining_millis.saturating_sub(statement_grace).max(1);
    let lock_headroom = (statement_millis / 10).clamp(1, MAX_LOCK_TIMEOUT_HEADROOM.as_millis());
    let lock_millis = statement_millis.saturating_sub(lock_headroom).max(1);
    Some((format!("{statement_millis}ms"), format!("{lock_millis}ms")))
}

pub(crate) fn advisory_lock_id(counter_key: CounterKey) -> i64 {
    let mut digest = Sha256::new();
    digest.update(ADVISORY_LOCK_DOMAIN);
    digest.update(counter_key.to_bytes());
    let digest = digest.finalize();
    let mut id_bytes = [0_u8; 8];
    let id_length = id_bytes.len();
    id_bytes.copy_from_slice(&digest[..id_length]);
    i64::from_be_bytes(id_bytes)
}

// Persistent cross-replica shard formula; must match generated `capacity_shard`
// table columns and advisory-lock keys.
pub(crate) fn capacity_shard(counter_key: CounterKey) -> u8 {
    counter_key.fingerprint().as_bytes()[0] ^ counter_key.subject().as_bytes()[0]
}

pub(crate) fn shard_admits_new_row(stored_rows: u64, pending_rows: u32, maximum_rows: u32) -> bool {
    stored_rows.saturating_add(u64::from(pending_rows)) < u64::from(maximum_rows)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::Instant;

    use runlimit_core::{KeyHasher, PolicyId, QuotaPeriod, ScopeId, attempts::AttemptPolicy};

    use super::{
        SERVER_TIMEOUT_GRACE, capacity_shard, remaining_server_timeout_settings,
        shard_admits_new_row,
    };
    use crate::statements::fixed_window::CLEANUP_SQL;

    #[test]
    fn attempt_capacity_shard_protocol_has_a_golden_vector() {
        let millis = |value| QuotaPeriod::new(Duration::from_millis(value)).unwrap();
        let policy = AttemptPolicy::new(
            PolicyId::new("sign-in").unwrap(),
            ScopeId::new("account").unwrap(),
            millis(1_000),
            millis(60_000),
            millis(600_000),
            millis(30_000),
        )
        .unwrap();
        let subject = KeyHasher::new([0x42; 32])
            .unwrap()
            .hash_attempt_for(&policy, b"user@example.test");

        assert_eq!(capacity_shard(subject.counter_key()), 254);
    }

    #[test]
    fn a_shard_admits_a_new_row_only_below_its_bound() {
        assert!(shard_admits_new_row(0, 0, 1));
        assert!(!shard_admits_new_row(1, 0, 1));
        assert!(!shard_admits_new_row(0, 1, 1));
        assert!(shard_admits_new_row(2, 1, 4));
        assert!(!shard_admits_new_row(3, 1, 4));
        assert!(!shard_admits_new_row(4, 0, 4));
        assert!(!shard_admits_new_row(9, 0, 4));
        assert!(!shard_admits_new_row(0, 0, 0));
        assert!(!shard_admits_new_row(u64::MAX, u32::MAX, u32::MAX));
    }

    #[tokio::test(start_paused = true)]
    async fn a_reached_or_passed_deadline_leaves_no_server_timeout_to_set() {
        let now = Instant::now();

        assert_eq!(remaining_server_timeout_settings(now), None);
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(remaining_server_timeout_settings(now), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_remaining_budget_sets_server_timeouts_with_a_one_millisecond_floor() {
        let now = Instant::now();
        let timeouts = |budget| remaining_server_timeout_settings(now + budget);

        assert_eq!(
            timeouts(Duration::from_nanos(1)),
            Some(("1ms".to_owned(), "1ms".to_owned()))
        );
        assert_eq!(
            timeouts(SERVER_TIMEOUT_GRACE),
            Some(("1ms".to_owned(), "1ms".to_owned()))
        );
        assert_eq!(
            timeouts(Duration::from_millis(70)),
            Some(("45ms".to_owned(), "41ms".to_owned()))
        );
        assert_eq!(
            timeouts(Duration::from_millis(250)),
            Some(("225ms".to_owned(), "203ms".to_owned()))
        );
        assert_eq!(
            timeouts(Duration::from_secs(1)),
            Some(("900ms".to_owned(), "850ms".to_owned()))
        );
        assert_eq!(
            timeouts(Duration::from_secs(3)),
            Some(("2900ms".to_owned(), "2850ms".to_owned()))
        );
    }

    #[test]
    fn cleanup_query_identifies_rows_without_system_columns() {
        for system_column in ["ctid", "xmin", "xmax", "cmin", "cmax", "tableoid"] {
            assert!(
                !CLEANUP_SQL.sql().contains(system_column),
                "cleanup reads the {system_column} system column"
            );
        }
        assert!(
            CLEANUP_SQL
                .sql()
                .contains("windows.config_fingerprint = expired.config_fingerprint")
        );
        assert!(
            CLEANUP_SQL
                .sql()
                .contains("AND windows.subject_key = expired.subject_key")
        );
    }
}
