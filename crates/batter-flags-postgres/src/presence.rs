use crate::{ErrorClass, PooledStore, StoreError, ValidationError, catalogs::CatalogPublication};
use batter_flags_core::{FlagKey, Version, low_level::Base};
use batter_sqlx::PgScopedSql;
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

mod stop;
pub use stop::{StopFailure, StopOutcome};

const ROW_ENCODING: i16 = 1;
const SAMPLE_LIMIT: usize = 64;

/// A process's identity in the store, a UUID v7 minted once per process.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ProcessId(Uuid);

impl ProcessId {
    pub(crate) fn stored(uuid: Uuid) -> Self {
        Self(uuid)
    }

    /// The UUID as stored in `flag_processes.process_id`.
    pub fn as_uuid(&self) -> Uuid {
        self.0
    }
}

/// An application, environment or build name on a process row: 1 to 96
/// ASCII letters, digits, `.`, `_`, `-` or `+`.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ProcessLabel(String);

impl ProcessLabel {
    /// Validates `value`.
    pub fn new(value: &str) -> Result<Self, ValidationError> {
        let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"._-+".contains(&byte);
        if value.is_empty() || value.len() > 96 || !value.bytes().all(allowed) {
            return Err(ValidationError);
        }
        Ok(Self(value.to_owned()))
    }

    /// The validated text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Publication reported by a heartbeat. Confirming rollout also requires the event identity
/// from an accepted primary read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnapshotReport {
    /// Nothing is published yet; the process serves its declared base.
    NotLoaded,
    /// The last-good file is published at this version.
    PersistedFile(Version),
    /// A control-plane read is published at this version.
    ControlPlane(Version),
}

impl SnapshotReport {
    fn columns(self) -> Result<(&'static str, Option<i64>), StoreError> {
        let stored = |version: Version| {
            i64::try_from(version.get())
                .map_err(|_| StoreError::classified(ErrorClass::InvalidData))
        };
        Ok(match self {
            Self::NotLoaded => ("not_loaded", None),
            Self::PersistedFile(version) => ("persisted_file", Some(stored(version)?)),
            Self::ControlPlane(version) => ("control_plane", Some(stored(version)?)),
        })
    }

    pub(crate) fn stored(source: &str, stored: Option<i64>) -> Result<Self, StoreError> {
        let version = |version: Option<i64>| {
            version
                .ok_or_else(|| StoreError::classified(ErrorClass::InvalidData))
                .and_then(crate::load::version)
        };
        match (source, stored) {
            ("not_loaded", None) => Ok(Self::NotLoaded),
            ("persisted_file", v) => Ok(Self::PersistedFile(version(v)?)),
            ("control_plane", v) => Ok(Self::ControlPlane(version(v)?)),
            _ => Err(StoreError::classified(ErrorClass::InvalidData)),
        }
    }
}

/// A bounded list of keys: at most 64, sorted, with a count of the rest.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct KeySample {
    keys: Vec<FlagKey>,
    overflow: u64,
}

impl KeySample {
    /// Samples `keys`: duplicates are dropped, the first 64 in key order are
    /// listed and the others counted.
    pub fn of(keys: impl IntoIterator<Item = FlagKey>) -> Self {
        let mut keys: Vec<FlagKey> = keys.into_iter().collect();
        keys.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
        keys.dedup_by(|a, b| a.as_str() == b.as_str());
        let rest = keys.split_off(keys.len().min(SAMPLE_LIMIT));
        Self {
            keys,
            overflow: rest.len() as u64,
        }
    }

    /// The listed keys, in key order.
    pub fn keys(&self) -> &[FlagKey] {
        &self.keys
    }

    /// How many keys were not listed.
    pub fn overflow(&self) -> u64 {
        self.overflow
    }

    fn columns(&self) -> Result<(Vec<&str>, i64), StoreError> {
        let overflow = i64::try_from(self.overflow)
            .map_err(|_| StoreError::classified(ErrorClass::InvalidData))?;
        Ok((self.keys.iter().map(FlagKey::as_str).collect(), overflow))
    }

    pub(crate) fn stored(keys: Vec<String>, overflow: i64) -> Result<Self, StoreError> {
        let invalid = |_| StoreError::classified(ErrorClass::InvalidData);
        Ok(Self {
            keys: keys
                .iter()
                .map(|key| {
                    FlagKey::new(key).map_err(|_| StoreError::classified(ErrorClass::InvalidData))
                })
                .collect::<Result<_, _>>()?,
            overflow: u64::try_from(overflow).map_err(invalid)?,
        })
    }
}

/// Per-process heartbeat lifetime and post-expiry retention, each from one second to 24 hours
/// in whole seconds. Pruning uses the stored cadence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cadence {
    liveness: i32,
    retention: i32,
}

impl Cadence {
    /// Validates both durations.
    pub fn new(liveness: Duration, retention: Duration) -> Result<Self, ValidationError> {
        let seconds = |duration: Duration| {
            let whole = duration.subsec_nanos() == 0;
            match i32::try_from(duration.as_secs()) {
                Ok(secs @ 1..=86_400) if whole => Ok(secs),
                _ => Err(ValidationError),
            }
        };
        Ok(Self {
            liveness: seconds(liveness)?,
            retention: seconds(retention)?,
        })
    }
}

/// Store-bound process identity with a catalog and revisions from one [`Base`]. Heartbeats
/// require exclusive access. Stopping consumes the identity and prevents further heartbeats.
///
/// ```compile_fail,E0382
/// # async fn example(mut presence: batter_flags_postgres::ProcessPresence,
/// #     report: batter_flags_postgres::PresenceReport) {
/// # let deadline = tokio::time::Instant::now();
/// let _ = presence.stop(deadline).await;
/// let _ = presence.heartbeat(&report, deadline).await;
/// # }
/// ```
///
/// ```compile_fail,E0599
/// # async fn example(other: batter_flags_postgres::PooledStore,
/// #     presence: batter_flags_postgres::ProcessPresence) {
/// # let deadline = tokio::time::Instant::now();
/// let _ = other.stop(presence, deadline).await;
/// # }
/// ```
pub struct ProcessPresence {
    store: crate::ServingStore,
    process: ProcessId,
    application: ProcessLabel,
    environment: ProcessLabel,
    build: ProcessLabel,
    catalog: CatalogPublication,
    revision: [u8; 32],
    shared_revision: [u8; 32],
    cadence: Cadence,
}

/// The names a process row carries.
#[derive(Clone, Debug)]
pub struct ProcessLabels {
    /// The application the process belongs to.
    pub application: ProcessLabel,
    /// The environment class the process resolved for.
    pub environment: ProcessLabel,
    /// The build the process runs.
    pub build: ProcessLabel,
}

impl std::fmt::Debug for ProcessPresence {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProcessPresence")
            .field("process", &self.process)
            .field("application", &self.application)
            .field("environment", &self.environment)
            .field("build", &self.build)
            .field("cadence", &self.cadence)
            .finish_non_exhaustive()
    }
}

impl ProcessPresence {
    /// Mints a process id, for `store`, for the process whose declared base
    /// is `base`: its catalog's manifest and both of its revisions are taken
    /// from it.
    pub fn new(store: &PooledStore, labels: ProcessLabels, base: &Base, cadence: Cadence) -> Self {
        store.serving().presence(labels, base, cadence)
    }

    pub(crate) fn for_serving(
        store: crate::ServingStore,
        labels: ProcessLabels,
        base: &Base,
        cadence: Cadence,
    ) -> Self {
        Self {
            store,
            process: ProcessId(Uuid::now_v7()),
            application: labels.application,
            environment: labels.environment,
            build: labels.build,
            catalog: CatalogPublication::new(&base.catalog().manifest()),
            revision: *base.revision().as_bytes(),
            shared_revision: *base.shared_revision().as_bytes(),
            cadence,
        }
    }

    /// The minted process id.
    pub fn process(&self) -> ProcessId {
        self.process
    }
}

/// What changes between heartbeats.
#[derive(Clone, Debug)]
pub struct PresenceReport {
    /// What the process has published.
    pub snapshot: SnapshotReport,
    /// Keys the process holds because it could not apply their rows.
    pub held: KeySample,
    /// Kill switches the process's settings floor holds engaged.
    pub floor_engaged: KeySample,
}

/// Snapshot evidence supplied by a heartbeat. Only an accepted read carries
/// the immutable event identity the fleet can check against its audit history.
#[derive(Clone, Copy, Debug)]
pub enum HeartbeatSnapshot {
    /// A report of the source and counter, without an audit identity.
    Reported(SnapshotReport),
    /// The publication identity returned by the primary read the process accepted.
    Published(crate::Publication),
}

impl ProcessPresence {
    /// Publishes the catalog and renews presence using server time after locking the row. A
    /// heartbeat cannot clear a stop. A later heartbeat restates presence after an uncertain
    /// commit.
    pub async fn heartbeat(
        &mut self,
        report: &PresenceReport,
        deadline: Instant,
    ) -> Result<(), StoreError> {
        self.heartbeat_observed(
            HeartbeatSnapshot::Reported(report.snapshot),
            &report.held,
            &report.floor_engaged,
            deadline,
        )
        .await
    }

    /// Send this snapshot evidence and the held keys of that same publication.
    /// Checks the schema revision in the heartbeat transaction before publishing the catalog.
    ///
    /// ```no_run
    /// # use batter_flags_postgres::{HeartbeatSnapshot, KeySample, ProcessPresence, Publication};
    /// # async fn example(presence: &mut ProcessPresence, accepted: Publication, held: &KeySample, floor: &KeySample, deadline: tokio::time::Instant) -> Result<(), batter_flags_postgres::StoreError> {
    /// presence.heartbeat_observed(HeartbeatSnapshot::Published(accepted), held, floor, deadline).await?;
    /// # Ok(()) }
    /// ```
    pub async fn heartbeat_observed(
        &mut self,
        snapshot: HeartbeatSnapshot,
        held: &KeySample,
        floor_engaged: &KeySample,
        deadline: Instant,
    ) -> Result<(), StoreError> {
        let (report, publication_id) = match snapshot {
            HeartbeatSnapshot::Reported(report) => (report, None),
            HeartbeatSnapshot::Published(publication) => (
                SnapshotReport::ControlPlane(publication.version()),
                Some(publication.id()),
            ),
        };
        let (source, version) = report.columns()?;
        let (held, held_overflow) = held.columns()?;
        let (floor, floor_overflow) = floor_engaged.columns()?;
        let store = self.store.clone();
        let presence = self;
        store.atomically(deadline, async |sql| {
            crate::store::require_schema(sql.executor()).await?;
            identity_lock(sql, presence.process).await?;
            // An INSERT waiting for a prune to commit would keep its pre-wait VALUES
            // timestamps. Settle the prior row here while the identity lock excludes
            // another publisher, so either branch of the upsert samples the clock later.
            sqlx::query("SELECT process_id FROM flags.flag_processes WHERE process_id = $1 FOR UPDATE")
                .bind(presence.process.0)
                .execute(sql.executor()).await?;
            let digest = &presence.catalog.manifest_digest()[..];
            // A concurrent prune may delete the catalog between an insert that
            // found it and the read that locks it; publishing again settles it.
            let mut attempts = 0;
            while !referenced(sql, digest).await? {
                attempts += 1;
                if attempts > 3 {
                    return Err(StoreError::classified(ErrorClass::Database));
                }
                presence.catalog.insert(sql).await?;
            }
            sqlx::query("UPDATE flags.flag_catalogs SET last_referenced_at = clock_timestamp() WHERE manifest_digest = $1 AND last_referenced_at < clock_timestamp() - interval '1 day'")
                .bind(digest).execute(sql.executor()).await?;
            sqlx::query("INSERT INTO flags.flag_processes(process_id, application, environment, build, manifest_digest, snapshot_source, snapshot_version, declared_revision, declared_shared_revision, row_encoding, held_keys, held_overflow, floor_engaged_keys, floor_overflow, liveness_seconds, retention_seconds, expires_at, last_seen_at, publication_id) \
                VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16, clock_timestamp() + $15 * interval '1 second', clock_timestamp(), $17) \
                ON CONFLICT (process_id) DO UPDATE SET publication_id = EXCLUDED.publication_id, snapshot_source = EXCLUDED.snapshot_source, snapshot_version = EXCLUDED.snapshot_version, row_encoding = EXCLUDED.row_encoding, held_keys = EXCLUDED.held_keys, held_overflow = EXCLUDED.held_overflow, floor_engaged_keys = EXCLUDED.floor_engaged_keys, floor_overflow = EXCLUDED.floor_overflow, liveness_seconds = EXCLUDED.liveness_seconds, retention_seconds = EXCLUDED.retention_seconds, expires_at = clock_timestamp() + EXCLUDED.liveness_seconds * interval '1 second', last_seen_at = clock_timestamp()")
                .bind(presence.process.0)
                .bind(presence.application.as_str())
                .bind(presence.environment.as_str())
                .bind(presence.build.as_str())
                .bind(digest)
                .bind(source)
                .bind(version)
                .bind(&presence.revision[..])
                .bind(&presence.shared_revision[..])
                .bind(ROW_ENCODING)
                .bind(&held)
                .bind(held_overflow)
                .bind(&floor)
                .bind(floor_overflow)
                .bind(presence.cadence.liveness)
                .bind(presence.cadence.retention)
                .bind(publication_id)
                .execute(sql.executor()).await?;
            Ok(())
        })
        .await
    }
}

const IDENTITY_CLASS: i32 = 0x6266_6c70;

// The advisory lock exists before the first heartbeat inserts a row, so a concurrent stop
// cannot miss an in-flight insert.
pub(crate) async fn identity_lock(
    sql: &mut PgScopedSql<'_>,
    process: ProcessId,
) -> Result<(), StoreError> {
    let id = process.0.as_u128();
    let folded = (id ^ (id >> 32) ^ (id >> 64) ^ (id >> 96)) as u32;
    sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
        .bind(IDENTITY_CLASS)
        .bind(i32::from_ne_bytes(folded.to_ne_bytes()))
        .execute(sql.executor())
        .await?;
    Ok(())
}

// Key-share locks coexist across heartbeats but make a pruning FOR UPDATE SKIP LOCKED skip this
// catalog.
async fn referenced(sql: &mut PgScopedSql<'_>, digest: &[u8]) -> Result<bool, StoreError> {
    Ok(sqlx::query(
        "SELECT manifest_digest FROM flags.flag_catalogs WHERE manifest_digest = $1 FOR KEY SHARE",
    )
    .bind(digest)
    .fetch_optional(sql.executor())
    .await?
    .is_some())
}
