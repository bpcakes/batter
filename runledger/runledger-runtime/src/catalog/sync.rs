use runledger_postgres::DbPool;
use runledger_postgres::jobs::{
    JobDefinitionCatalogSyncMode, sync_catalog_job_definitions_exact_tx,
    sync_catalog_job_definitions_tx,
};

use super::{
    CatalogError, JobCatalog, JobCatalogExactSyncReport, JobCatalogSyncReport, JobCatalogSyncScope,
};

impl JobCatalog {
    /// Idempotently upserts catalog jobs into `job_definitions` without removing absent jobs.
    /// Enabled entries preserve operator-disabled rows; disabled entries set `is_enabled = false`
    /// (briefly locking `job_schedules` and `job_definitions`). Errors on bad defaults or DB fail.
    pub async fn sync_definitions(
        &self,
        pool: &DbPool,
    ) -> Result<JobCatalogSyncReport, CatalogError> {
        self.validate_defaults()?;

        let mut tx = pool.begin().await.map_err(|error| {
            CatalogError::SyncFailure(Box::new(
                runledger_postgres::Error::from_query_sqlx_with_context(
                    "begin job catalog definition sync",
                    error,
                ),
            ))
        })?;

        let definitions = self.catalog_definitions();
        let mode = JobDefinitionCatalogSyncMode::PreserveExistingEnabledForEnabledDefinitions;
        let report = sync_catalog_job_definitions_tx(&mut tx, &definitions, mode)
            .await
            .map_err(CatalogError::from_definition_catalog_sync_error)?;

        tx.commit().await.map_err(|error| {
            CatalogError::CommitFailure(Box::new(runledger_postgres::Error::commit_unconfirmed(
                "commit job catalog definition sync",
                error,
            )))
        })?;

        Ok(JobCatalogSyncReport {
            disabled_catalog_job_types: report.disabled_catalog_job_types,
        })
    }

    /// Upserts catalog jobs, restores `is_enabled`, and disables absent scoped DB definitions
    /// (briefly locking `job_schedules` and `job_definitions`). Fails if `scope`/catalog is
    /// invalid, catalog jobs sit outside `scope`, or active schedules reference disabled jobs.
    pub async fn sync_definitions_exact(
        &self,
        pool: &DbPool,
        scope: &JobCatalogSyncScope,
    ) -> Result<JobCatalogExactSyncReport, CatalogError> {
        self.validate_defaults()?;
        self.validate_exact_sync_scope(scope)?;

        let mut tx = pool.begin().await.map_err(|error| {
            CatalogError::SyncFailure(Box::new(
                runledger_postgres::Error::from_query_sqlx_with_context(
                    "begin exact job catalog definition sync",
                    error,
                ),
            ))
        })?;

        let scope_job_types = scope.job_types_for_storage();
        let definitions = self.catalog_definitions();
        let report = sync_catalog_job_definitions_exact_tx(&mut tx, &definitions, &scope_job_types)
            .await
            .map_err(CatalogError::from_definition_catalog_sync_error)?;

        tx.commit().await.map_err(|error| {
            CatalogError::CommitFailure(Box::new(runledger_postgres::Error::commit_unconfirmed(
                "commit exact job catalog definition sync",
                error,
            )))
        })?;

        Ok(JobCatalogExactSyncReport {
            disabled_absent_job_types: report.disabled_absent_job_types,
            disabled_catalog_job_types: report.disabled_catalog_job_types,
        })
    }

    fn catalog_definitions(&self) -> Vec<runledger_postgres::jobs::JobDefinitionUpsert<'static>> {
        self.jobs
            .values()
            .map(|entry| self.materialize_definition(entry))
            .collect()
    }
}
