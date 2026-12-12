mod bounded;
pub use bounded::{PgMigrationTimeoutError, PgMigrationTimeouts};

use std::fmt;

use sqlx::migrate::Migrator;

use crate::SqlxFailure;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoTxMigrationPolicy {
    Reject,
    AllowDriverReplay,
}

/// A migration bundle includes non-transactional (`no_tx`) forward migrations
/// without explicit caller authorization for SQLx 0.9.1's driver-level resend.
///
/// SQLx executes `no_tx` migrations outside a server transaction via the simple
/// query protocol. Under SQLx 0.9.1 (`#4375`), a statement outside a transaction
/// whose first server response is SQLSTATE `26000` or stale-plan `0A000` is sent
/// again automatically, which can repeat non-transactional side effects (for
/// example sequence advances inside a `DO` block).
///
/// Carried as the source of `sqlx::Error::Configuration` inside [`SqlxFailure`]
/// (and [`crate::managed::ManagedApplyError::Migration`]). Refusal happens
/// before taking any server lock or sending SQL, and retires the lease.
///
/// Migration: [`crate::PgLease::migrate`], [`crate::PgLease::migrate_and_apply`]
/// and [`crate::PgLease::migrate_and_apply_with`] now refuse `no_tx` forward
/// migrations by default. Callers whose `no_tx` migrations are safe to repeat on
/// driver resend must opt in explicitly through
/// [`crate::low_level::migrate_allowing_no_tx_replay`],
/// [`crate::low_level::migrate_and_apply_allowing_no_tx_replay`], or
/// [`crate::low_level::migrate_and_apply_with_allowing_no_tx_replay`].
///
/// ```
/// # fn example(error: &batter_sqlx::SqlxFailure) -> bool {
/// use batter_sqlx::NonTransactionalMigration;
/// matches!(
///     error.native(),
///     sqlx::Error::Configuration(source) if source.is::<NonTransactionalMigration>()
/// )
/// # }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct NonTransactionalMigration;

impl fmt::Display for NonTransactionalMigration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "non-transactional SQLx migrations require explicit driver-replay authorization",
        )
    }
}

impl std::error::Error for NonTransactionalMigration {}

pub(crate) fn validate_migrator(
    migrator: &Migrator,
    policy: NoTxMigrationPolicy,
) -> Result<(), SqlxFailure> {
    match policy {
        NoTxMigrationPolicy::AllowDriverReplay => Ok(()),
        NoTxMigrationPolicy::Reject => {
            if has_no_tx_forward_migration(migrator) {
                Err(SqlxFailure::from(sqlx::Error::Configuration(Box::new(
                    NonTransactionalMigration,
                ))))
            } else {
                Ok(())
            }
        }
    }
}

fn has_no_tx_forward_migration(migrator: &Migrator) -> bool {
    migrator.no_tx
        || migrator
            .iter()
            .any(|migration| !migration.migration_type.is_down_migration() && migration.no_tx)
}

#[cfg(test)]
mod tests {
    use std::{
        net::Ipv4Addr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use batter_core::operation::OperationOwner;
    use sqlx::{
        SqlSafeStr,
        migrate::{Migration, MigrationType, Migrator},
        postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;
    use crate::{
        PgLease, low_level,
        managed::{
            ManagedApplyError, ManagedApplyWithError, ManagedObject, ManagedObjectManifest,
            ManagedRevision, PublicExecute,
        },
        verification::{QualifiedName, RoutineSignature, RoutineType},
    };

    fn sample_manifest() -> ManagedObjectManifest {
        let signature = RoutineSignature::new(
            "app",
            "total",
            [RoutineType::new("pg_catalog", "int8").expect("routine type")],
        )
        .expect("routine signature");
        let object = ManagedObject::function(
            signature,
            "CREATE OR REPLACE FUNCTION app.total(amount bigint) RETURNS bigint \
             LANGUAGE sql IMMUTABLE RETURN amount * 2;",
        )
        .expect("managed function");
        ManagedObjectManifest::new(
            ManagedRevision::new(1).expect("revision"),
            QualifiedName::new("app", "managed_objects").expect("ledger name"),
            PublicExecute::Revoke,
            [object],
            [],
        )
        .expect("managed manifest")
    }

    #[derive(Clone, Copy)]
    enum TxMode {
        Transactional,
        NoTx,
    }

    fn single(kind: MigrationType, mode: TxMode) -> Migrator {
        Migrator::with_migrations(vec![Migration::new(
            1,
            "sample".into(),
            kind,
            "SELECT 1".into_sql_str(),
            matches!(mode, TxMode::NoTx),
        )])
    }

    fn is_non_transactional_failure(error: &SqlxFailure) -> bool {
        matches!(
            error.native(),
            sqlx::Error::Configuration(source) if source.is::<NonTransactionalMigration>()
        )
    }

    async fn start_recording_peer() -> (
        PgConnectOptions,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind loopback peer");
        let address = listener.local_addr().expect("peer address");
        let sql_frames = Arc::new(AtomicUsize::new(0));
        let recorded = Arc::clone(&sql_frames);
        let task = tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut len_buf = [0_u8; 4];
            if stream.read_exact(&mut len_buf).await.is_err() {
                return;
            }
            let len = usize::try_from(u32::from_be_bytes(len_buf)).expect("startup length");
            let mut body = vec![0_u8; len.saturating_sub(4)];
            if stream.read_exact(&mut body).await.is_err() {
                return;
            }
            // AuthenticationOk + ReadyForQuery('I')
            if stream
                .write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I")
                .await
                .is_err()
            {
                return;
            }
            let mut tag = [0_u8; 1];
            if stream.read_exact(&mut tag).await.is_ok()
                && stream.read_exact(&mut len_buf).await.is_ok()
            {
                let frame_len = usize::try_from(u32::from_be_bytes(len_buf)).expect("frame length");
                let mut payload = vec![0_u8; frame_len.saturating_sub(4)];
                if stream.read_exact(&mut payload).await.is_ok() && tag[0] != b'X' {
                    recorded.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        let options = PgConnectOptions::new_without_pgpass()
            .host("127.0.0.1")
            .hostaddr(address.ip())
            .port(address.port())
            .username("postgres")
            .database("postgres")
            .ssl_mode(PgSslMode::Disable);
        (options, sql_frames, task)
    }

    async fn run_against_peer<T>(work: impl AsyncFnOnce(PgLease) -> T) -> (T, usize) {
        let context = OperationOwner::new(Duration::from_secs(5))
            .expect("valid budget")
            .into_context();
        let (options, frames, peer) = start_recording_peer().await;
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .test_before_acquire(false)
            .connect_with(options)
            .await
            .expect("connect mock peer");
        let lease = PgLease::acquire(&pool, &context)
            .await
            .expect("acquire lease");
        let outcome = work(lease).await;
        pool.close().await;
        peer.await.expect("peer finishes");
        (outcome, frames.load(Ordering::SeqCst))
    }

    #[test]
    fn reject_policy_refuses_no_tx_forward_migrations_and_allows_transactional_bundles() {
        for migrator in [
            single(MigrationType::Simple, TxMode::NoTx),
            single(MigrationType::ReversibleUp, TxMode::NoTx),
            {
                let mut bundle = single(MigrationType::Simple, TxMode::Transactional);
                bundle.no_tx = true;
                bundle
            },
        ] {
            let error = validate_migrator(&migrator, NoTxMigrationPolicy::Reject)
                .expect_err("no_tx forward migration must be refused");
            assert!(is_non_transactional_failure(&error));
            assert_eq!(format!("{error}"), "PostgreSQL operation failed");
            assert_eq!(format!("{error:?}"), "PostgreSQL operation failed");
            assert!(
                validate_migrator(&migrator, NoTxMigrationPolicy::AllowDriverReplay).is_ok(),
                "explicit opt-in policy authorizes no_tx migration"
            );
        }

        for allowed in [
            single(MigrationType::Simple, TxMode::Transactional),
            single(MigrationType::ReversibleUp, TxMode::Transactional),
            single(MigrationType::ReversibleDown, TxMode::NoTx),
        ] {
            assert!(validate_migrator(&allowed, NoTxMigrationPolicy::Reject).is_ok());
        }
    }

    #[tokio::test]
    async fn protected_migration_paths_reject_no_tx_before_sending_any_sql() {
        let manifest = sample_manifest();
        let no_tx = single(MigrationType::Simple, TxMode::NoTx);

        let (error, frames) =
            run_against_peer(async |lease| lease.migrate(&no_tx).await.expect_err("refuse no_tx"))
                .await;
        assert!(is_non_transactional_failure(&error));
        assert_eq!(frames, 0);

        let (error, frames) = run_against_peer(async |lease| {
            let budget = Duration::from_secs(2);
            let limits = PgMigrationTimeouts::new(budget, budget, budget).expect("valid limits");
            lease
                .migrate_until(&no_tx, limits, tokio::time::Instant::now() + budget)
                .await
                .expect_err("refuse no_tx before resetting the session")
        })
        .await;
        assert!(matches!(
            error,
            crate::PgDeadlineError::Failed(crate::PgTransactionError::Query(ref cause))
                if is_non_transactional_failure(cause)
        ));
        assert_eq!(frames, 0, "bounded migration must reject before any SQL");

        let (error, frames) = run_against_peer(async |lease| {
            lease
                .migrate_and_apply(&no_tx, &manifest)
                .await
                .expect_err("refuse no_tx")
        })
        .await;
        assert!(matches!(
            error,
            ManagedApplyError::Migration(ref cause) if is_non_transactional_failure(cause)
        ));
        assert_eq!(frames, 0);

        let (error, frames) = run_against_peer(async |lease| {
            lease
                .migrate_and_apply_with(&no_tx, &manifest, async |_| Ok::<(), std::io::Error>(()))
                .await
                .expect_err("refuse no_tx")
        })
        .await;
        assert!(matches!(
            error,
            ManagedApplyWithError::Apply(ManagedApplyError::Migration(ref cause))
                if is_non_transactional_failure(cause)
        ));
        assert_eq!(frames, 0);
    }

    #[tokio::test]
    async fn low_level_no_tx_migration_helpers_reach_the_wire() {
        let manifest = sample_manifest();
        let no_tx = single(MigrationType::Simple, TxMode::NoTx);

        let (error, frames) = run_against_peer(async |lease| {
            low_level::migrate_allowing_no_tx_replay(lease, &no_tx)
                .await
                .expect_err("mock peer closes after first frame")
        })
        .await;
        assert!(!is_non_transactional_failure(&error));
        assert!(frames >= 1);

        let (error, frames) = run_against_peer(async |lease| {
            low_level::migrate_and_apply_allowing_no_tx_replay(lease, &no_tx, &manifest)
                .await
                .expect_err("mock peer closes after first frame")
        })
        .await;
        assert!(matches!(
            error,
            ManagedApplyError::Migration(ref cause) if !is_non_transactional_failure(cause)
        ));
        assert!(frames >= 1);

        let (error, frames) = run_against_peer(async |lease| {
            low_level::migrate_and_apply_with_allowing_no_tx_replay(
                lease,
                &no_tx,
                &manifest,
                async |_| Ok::<(), std::io::Error>(()),
            )
            .await
            .expect_err("mock peer closes after first frame")
        })
        .await;
        assert!(matches!(
            error,
            ManagedApplyWithError::Apply(ManagedApplyError::Migration(ref cause))
                if !is_non_transactional_failure(cause)
        ));
        assert!(frames >= 1);
    }
}
