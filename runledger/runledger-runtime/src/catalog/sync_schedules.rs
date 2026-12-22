use chrono::Utc;
use runledger_postgres::DbPool;
use runledger_postgres::jobs::{
    JobScheduleCatalogSyncEntry, JobScheduleUpsert, deactivate_schedules_absent_from_names_tx,
    prepare_schedule_exact_sync_critical_section_tx, sync_catalog_job_schedules_tx,
};
use tracing::warn;

use super::schedule_spec::CatalogJobScheduleSpec;
use super::{CatalogError, JobCatalog, JobCatalogScheduleSyncReport, JobCatalogScheduleSyncScope};

enum ScheduleSyncMode<'a> {
    Additive,
    Exact {
        scope: &'a JobCatalogScheduleSyncScope,
    },
}

fn warn_disabled_definitions(schedules: &[&JobScheduleUpsert<'_>]) {
    for schedule in schedules {
        warn!(
            schedule_name = schedule.name,
            job_type = %schedule.job_type,
            "schedule stored inactive because its job definition is disabled"
        );
    }
}

impl JobCatalog {
    /// Builds a `JobCatalogScheduleSyncScope` from schedules registered via [`Self::schedule`].
    /// Returns [`CatalogError::InvalidExactScheduleSyncScope`] if no schedules are registered.
    pub fn schedule_sync_scope(&self) -> Result<JobCatalogScheduleSyncScope, CatalogError> {
        JobCatalogScheduleSyncScope::schedule_names(
            self.schedules.iter().map(|stored| stored.name.clone()),
        )
    }

    /// Idempotently upserts [`Self::schedule`] specs after [`Self::sync_definitions`], keeping
    /// `organization_id` and unchanged `next_fire_at` while overwriting `is_active`. An active
    /// schedule whose stored job definition is disabled is kept inactive, reported and logged.
    ///
    /// # Errors
    /// Invalid specs, job types unknown to or disabled in the catalog, missing stored definitions,
    /// or persistence failures.
    pub async fn sync_schedules(
        &self,
        pool: &DbPool,
    ) -> Result<JobCatalogScheduleSyncReport, CatalogError> {
        let specs: Vec<CatalogJobScheduleSpec<'_>> = self
            .schedules
            .iter()
            .map(|stored| stored.as_spec())
            .collect();
        self.sync_schedules_impl(pool, &specs, ScheduleSyncMode::Additive)
            .await
    }

    /// Upserts caller-provided `specs` (ignoring [`Self::schedule`]) like [`Self::sync_schedules`].
    /// Also errors on duplicate names.
    pub async fn sync_schedules_with<'a>(
        &self,
        pool: &DbPool,
        specs: &[CatalogJobScheduleSpec<'a>],
    ) -> Result<JobCatalogScheduleSyncReport, CatalogError> {
        self.sync_schedules_impl(pool, specs, ScheduleSyncMode::Additive)
            .await
    }

    /// Upserts [`Self::schedule`] specs and deactivates absent enabled schedules inside `scope`
    /// under a bounded table lock. Present rows are written like [`Self::sync_schedules`].
    /// Also fails on out-of-scope schedules or lock errors.
    pub async fn sync_schedules_exact(
        &self,
        pool: &DbPool,
        scope: &JobCatalogScheduleSyncScope,
    ) -> Result<JobCatalogScheduleSyncReport, CatalogError> {
        let specs: Vec<CatalogJobScheduleSpec<'_>> = self
            .schedules
            .iter()
            .map(|stored| stored.as_spec())
            .collect();
        self.sync_schedules_impl(pool, &specs, ScheduleSyncMode::Exact { scope })
            .await
    }

    /// Upserts `specs` (ignoring [`Self::schedule`]) and deactivates absent enabled schedules in
    /// `scope` under a bounded table lock (empty `specs` deactivates all in `scope`). Present rows
    /// are written like [`Self::sync_schedules`]. Also fails on out-of-scope or duplicate specs.
    pub async fn sync_schedules_exact_with<'a>(
        &self,
        pool: &DbPool,
        scope: &JobCatalogScheduleSyncScope,
        specs: &[CatalogJobScheduleSpec<'a>],
    ) -> Result<JobCatalogScheduleSyncReport, CatalogError> {
        self.sync_schedules_impl(pool, specs, ScheduleSyncMode::Exact { scope })
            .await
    }

    async fn sync_schedules_impl<'a>(
        &self,
        pool: &DbPool,
        specs: &[CatalogJobScheduleSpec<'a>],
        mode: ScheduleSyncMode<'_>,
    ) -> Result<JobCatalogScheduleSyncReport, CatalogError> {
        let entries = self.materialize_schedule_sync_entries(specs)?;
        if let ScheduleSyncMode::Exact { scope } = &mode {
            Self::validate_exact_schedule_sync_scope(scope, &entries)?;
        }

        if entries.is_empty() && matches!(&mode, ScheduleSyncMode::Additive) {
            return Ok(JobCatalogScheduleSyncReport {
                synced_schedule_names: Vec::new(),
                deactivated_absent_schedule_names: Vec::new(),
                disabled_definition_schedule_names: Vec::new(),
            });
        }

        let mut tx = pool.begin().await.map_err(|error| {
            CatalogError::ScheduleSyncFailure(Box::new(
                runledger_postgres::Error::from_query_sqlx_with_context(
                    "begin job catalog schedule sync",
                    error,
                ),
            ))
        })?;

        if matches!(&mode, ScheduleSyncMode::Exact { .. }) {
            prepare_schedule_exact_sync_critical_section_tx(&mut tx)
                .await
                .map_err(|error| {
                    CatalogError::ScheduleSyncCriticalSectionFailure(Box::new(error))
                })?;
        }

        let mut synced_schedule_names = Vec::with_capacity(entries.len());
        let mut disabled_definition_schedules = Vec::new();
        for entry in &entries {
            // Keep per-entry upserts so persistence failures can name the
            // schedule that failed. Catalog schedule sets are expected to stay
            // small enough for startup-time one-by-one sync.
            let report = sync_catalog_job_schedules_tx(&mut tx, std::slice::from_ref(entry))
                .await
                .map_err(|error| CatalogError::ScheduleSyncEntryFailure {
                    name: entry.upsert.name.to_owned(),
                    source: Box::new(error),
                })?;
            synced_schedule_names.extend(report.synced_schedule_names);
            if !report.disabled_definition_schedule_names.is_empty() {
                disabled_definition_schedules.push(&entry.upsert);
            }
        }

        let deactivated_absent_schedule_names = match mode {
            ScheduleSyncMode::Additive => Vec::new(),
            ScheduleSyncMode::Exact { scope } => deactivate_schedules_absent_from_names_tx(
                &mut tx,
                &scope.schedule_names_for_storage(),
                &synced_schedule_names,
            )
            .await
            .map_err(|error| CatalogError::DeactivateAbsentSchedulesFailure(Box::new(error)))?,
        };

        tx.commit().await.map_err(|error| {
            CatalogError::ScheduleSyncCommitFailure(Box::new(
                runledger_postgres::Error::commit_unconfirmed(
                    "commit job catalog schedule sync",
                    error,
                ),
            ))
        })?;

        warn_disabled_definitions(&disabled_definition_schedules);

        Ok(JobCatalogScheduleSyncReport {
            synced_schedule_names,
            deactivated_absent_schedule_names,
            disabled_definition_schedule_names: disabled_definition_schedules
                .into_iter()
                .map(|schedule| schedule.name.to_owned())
                .collect(),
        })
    }

    fn validate_exact_schedule_sync_scope(
        scope: &JobCatalogScheduleSyncScope,
        entries: &[JobScheduleCatalogSyncEntry<'_>],
    ) -> Result<(), CatalogError> {
        for entry in entries {
            if !scope.contains(entry.upsert.name) {
                return Err(CatalogError::ScheduleNameOutsideExactSyncScope {
                    name: entry.upsert.name.to_owned(),
                });
            }
        }

        Ok(())
    }

    fn materialize_schedule_sync_entries<'a>(
        &self,
        specs: &[CatalogJobScheduleSpec<'a>],
    ) -> Result<Vec<JobScheduleCatalogSyncEntry<'a>>, CatalogError> {
        let mut seen_names = std::collections::BTreeSet::new();
        let now = Utc::now();
        let mut entries = Vec::with_capacity(specs.len());

        for spec in specs {
            spec.validate_shape()
                .map_err(|field| CatalogError::InvalidScheduleSpec {
                    name: spec.name.to_owned(),
                    field,
                })?;

            if !seen_names.insert(spec.name) {
                return Err(CatalogError::DuplicateScheduleNameInSyncBatch {
                    name: spec.name.to_owned(),
                });
            }

            let job_type = self.require_catalog_enabled_job_type(spec.job_type)?;
            let next_fire_at = spec.next_fire_at.unwrap_or(now);

            entries.push(JobScheduleCatalogSyncEntry {
                upsert: JobScheduleUpsert {
                    name: spec.name,
                    job_type,
                    organization_id: spec.organization_id,
                    payload_template: spec.payload_template,
                    cron_expr: spec.cron_expr,
                    is_active: spec.is_active,
                    next_fire_at,
                    max_jitter_seconds: spec.max_jitter_seconds,
                },
            });
        }

        Ok(entries)
    }
}
