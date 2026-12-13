use std::{collections::BTreeSet, error::Error as StdError, fmt};

use crate::{DbTx, Error, QueryError, QueryErrorCategory, Result};
use runledger_core::jobs::JobTypeName;

use super::super::super::row_decode::parse_job_type_name;
use super::super::super::schedule_definition_guard::{
    self, GuardLockContext, ScheduleDefinitionLockError, ScheduleJobTypes,
};
use super::super::super::types::{JobDefinitionUpsert, JobScheduleJobTypeReference};
use super::crud::{DefinitionWrite, write_definition_tx};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobDefinitionCatalogSyncReport {
    pub disabled_absent_job_types: Vec<JobTypeName>,
    pub disabled_catalog_job_types: Vec<JobTypeName>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JobDefinitionCatalogSyncMode {
    /// Preserve stored `is_enabled` for enabled catalog definitions on conflict.
    ///
    /// This keeps operator pauses in place when a worker restarts with the same
    /// enabled catalog. Disabled definitions in the payload still write
    /// `is_enabled = false`.
    PreserveExistingEnabledForEnabledDefinitions,
    RestoreCatalogEnabledState,
}

#[derive(Debug)]
#[non_exhaustive]
pub enum JobDefinitionCatalogSyncError {
    ActiveScheduleForAbsentJobType(JobScheduleJobTypeReference),
    ActiveScheduleForDisabledJobType(JobScheduleJobTypeReference),
    CriticalSectionTimeoutFailure(Box<Error>),
    ScheduleLockFailure(Box<Error>),
    DefinitionLockFailure(Box<Error>),
    ScheduleCheckFailure(Box<Error>),
    ValidationFailure(Box<Error>),
    DefinitionInspectFailure(Box<Error>),
    DefinitionSyncFailure {
        job_type: String,
        source: Box<Error>,
    },
    DisableAbsentFailure(Box<Error>),
}

impl fmt::Display for JobDefinitionCatalogSyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ActiveScheduleForAbsentJobType(reference) => write!(
                f,
                "active schedule {} still references absent catalog job type {}",
                reference.schedule_name, reference.job_type
            ),
            Self::ActiveScheduleForDisabledJobType(reference) => write!(
                f,
                "active schedule {} still references disabled catalog job type {}",
                reference.schedule_name, reference.job_type
            ),
            Self::CriticalSectionTimeoutFailure(error) => {
                write!(
                    f,
                    "failed to bound job definition disable critical section: {error}"
                )
            }
            Self::ScheduleLockFailure(error) => write!(
                f,
                "failed to lock job schedules before disabling job definitions: {error}"
            ),
            Self::DefinitionLockFailure(error) => write!(
                f,
                "failed to lock job definitions before disabling job definitions: {error}"
            ),
            Self::ScheduleCheckFailure(error) => write!(
                f,
                "failed to check active schedules before disabling job definitions: {error}"
            ),
            Self::ValidationFailure(error) => {
                write!(f, "job definition catalog sync input is invalid: {error}")
            }
            Self::DefinitionInspectFailure(error) => {
                write!(
                    f,
                    "failed to inspect job definitions before catalog sync: {error}"
                )
            }
            Self::DefinitionSyncFailure { job_type, source } => {
                write!(f, "failed to sync job definition {job_type}: {source}")
            }
            Self::DisableAbsentFailure(error) => {
                write!(f, "failed to disable absent job definitions: {error}")
            }
        }
    }
}

impl StdError for JobDefinitionCatalogSyncError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::CriticalSectionTimeoutFailure(error)
            | Self::ScheduleLockFailure(error)
            | Self::DefinitionLockFailure(error)
            | Self::ScheduleCheckFailure(error)
            | Self::ValidationFailure(error)
            | Self::DefinitionInspectFailure(error)
            | Self::DefinitionSyncFailure { source: error, .. }
            | Self::DisableAbsentFailure(error) => Some(error.as_ref()),
            Self::ActiveScheduleForAbsentJobType(_) | Self::ActiveScheduleForDisabledJobType(_) => {
                None
            }
        }
    }
}

enum CatalogScope<'a> {
    Additive(JobDefinitionCatalogSyncMode),
    Exact(&'a [JobTypeName]),
}

struct DefinitionCatalogSync<'definitions, 'payload> {
    definitions: &'definitions [JobDefinitionUpsert<'payload>],
    mode: JobDefinitionCatalogSyncMode,
    disabled_job_types: Vec<String>,
    absent_job_types: Vec<String>,
}

impl<'definitions, 'payload> DefinitionCatalogSync<'definitions, 'payload> {
    fn prepare(
        definitions: &'definitions [JobDefinitionUpsert<'payload>],
        scope: CatalogScope<'_>,
    ) -> std::result::Result<Self, JobDefinitionCatalogSyncError> {
        let mut disabled_job_types = Vec::new();
        let mut catalog = BTreeSet::new();
        let exact = matches!(scope, CatalogScope::Exact(_));
        for definition in definitions {
            if definition.is_enabled && !exact {
                continue;
            }

            let raw = definition.job_type.as_str();
            let name = parse_job_type_name(raw.to_owned()).map_err(|error| {
                JobDefinitionCatalogSyncError::DefinitionInspectFailure(Box::new(error))
            })?;
            if !definition.is_enabled {
                disabled_job_types.push(name.into_inner());
            }
            if exact {
                catalog.insert(raw);
            }
        }
        disabled_job_types.sort();

        let (mode, absent_job_types) = match scope {
            CatalogScope::Additive(mode) => (mode, Vec::new()),
            CatalogScope::Exact(scope_job_types) => {
                validate_non_empty_job_types("exact catalog sync job definitions", definitions)
                    .and_then(|()| {
                        validate_non_empty_job_types("exact catalog sync scope", scope_job_types)
                    })
                    .map_err(|error| {
                        JobDefinitionCatalogSyncError::ValidationFailure(Box::new(error))
                    })?;
                (
                    JobDefinitionCatalogSyncMode::RestoreCatalogEnabledState,
                    job_types_absent_from_catalog(scope_job_types, &catalog),
                )
            }
        };

        Ok(Self {
            definitions,
            mode,
            disabled_job_types,
            absent_job_types,
        })
    }

    async fn execute(
        &self,
        tx: &mut DbTx<'_>,
    ) -> std::result::Result<JobDefinitionCatalogSyncReport, JobDefinitionCatalogSyncError> {
        // Preserve the disable protocol's lock and validation order: acquire
        // the guard, reject unsafe schedule references, write definitions, and
        // only then disable exact-scope rows absent from the catalog.
        if !self.disabled_job_types.is_empty() || !self.absent_job_types.is_empty() {
            prepare_definition_disable_critical_section_tx(tx).await?;
        }

        let disabled_catalog_job_types = self.inspect_disabled_catalog_definitions_tx(tx).await?;
        reject_active_schedules_tx(tx, ScheduleJobTypes::Absent(&self.absent_job_types)).await?;
        self.upsert_definitions_tx(tx).await?;
        let disabled_absent_job_types = self.disable_absent_definitions_tx(tx).await?;

        Ok(JobDefinitionCatalogSyncReport {
            disabled_absent_job_types,
            disabled_catalog_job_types,
        })
    }

    async fn inspect_disabled_catalog_definitions_tx(
        &self,
        tx: &mut DbTx<'_>,
    ) -> std::result::Result<Vec<JobTypeName>, JobDefinitionCatalogSyncError> {
        if self.disabled_job_types.is_empty() {
            return Ok(Vec::new());
        }

        reject_active_schedules_tx(tx, ScheduleJobTypes::Disabled(&self.disabled_job_types))
            .await?;
        list_job_types_missing_or_enabled_definitions_tx(tx, &self.disabled_job_types)
            .await
            .map_err(|error| {
                JobDefinitionCatalogSyncError::DefinitionInspectFailure(Box::new(error))
            })
    }

    async fn upsert_definitions_tx(
        &self,
        tx: &mut DbTx<'_>,
    ) -> std::result::Result<(), JobDefinitionCatalogSyncError> {
        // Exact sync restores catalog enabled state. Re-enabling cannot orphan
        // an active schedule, so it does not independently require the disable
        // guard when no definition is being disabled.
        let preserve_enabled =
            self.mode == JobDefinitionCatalogSyncMode::PreserveExistingEnabledForEnabledDefinitions;
        for definition in self.definitions {
            let write = if preserve_enabled && definition.is_enabled {
                DefinitionWrite::PreserveEnabled
            } else {
                DefinitionWrite::ApplyEnabled
            };
            write_definition_tx(tx, definition, write)
                .await
                .map_err(
                    |source| JobDefinitionCatalogSyncError::DefinitionSyncFailure {
                        job_type: definition.job_type.as_str().to_owned(),
                        source: Box::new(source),
                    },
                )?;
        }

        Ok(())
    }

    async fn disable_absent_definitions_tx(
        &self,
        tx: &mut DbTx<'_>,
    ) -> std::result::Result<Vec<JobTypeName>, JobDefinitionCatalogSyncError> {
        if self.absent_job_types.is_empty() {
            return Ok(Vec::new());
        }

        disable_enabled_job_definitions_tx(tx, &self.absent_job_types)
            .await
            .map_err(|error| JobDefinitionCatalogSyncError::DisableAbsentFailure(Box::new(error)))
    }
}

pub async fn sync_catalog_job_definitions_tx(
    tx: &mut DbTx<'_>,
    definitions: &[JobDefinitionUpsert<'_>],
    mode: JobDefinitionCatalogSyncMode,
) -> std::result::Result<JobDefinitionCatalogSyncReport, JobDefinitionCatalogSyncError> {
    DefinitionCatalogSync::prepare(definitions, CatalogScope::Additive(mode))?
        .execute(tx)
        .await
}

pub async fn sync_catalog_job_definitions_exact_tx(
    tx: &mut DbTx<'_>,
    definitions: &[JobDefinitionUpsert<'_>],
    scope_job_types: &[JobTypeName],
) -> std::result::Result<JobDefinitionCatalogSyncReport, JobDefinitionCatalogSyncError> {
    DefinitionCatalogSync::prepare(definitions, CatalogScope::Exact(scope_job_types))?
        .execute(tx)
        .await
}

async fn list_job_types_missing_or_enabled_definitions_tx(
    tx: &mut DbTx<'_>,
    job_types: &[String],
) -> Result<Vec<JobTypeName>> {
    let rows = sqlx::query_scalar!(
        "SELECT catalog.job_type as \"job_type!\"
         FROM unnest($1::text[]) AS catalog(job_type)
         LEFT JOIN job_definitions
            ON job_definitions.job_type = catalog.job_type
         WHERE job_definitions.job_type IS NULL
            OR job_definitions.is_enabled = true",
        job_types,
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("list missing or enabled job definitions", error)
    })?;

    parse_job_type_rows(rows)
}

async fn disable_enabled_job_definitions_tx(
    tx: &mut DbTx<'_>,
    job_types: &[String],
) -> Result<Vec<JobTypeName>> {
    validate_non_empty_job_types("disable enabled job definitions list", job_types)?;

    let rows = sqlx::query_scalar!(
        "UPDATE job_definitions
         SET is_enabled = false,
             updated_at = now()
         WHERE is_enabled = true
           AND job_type = ANY($1::text[])
         RETURNING job_type",
        job_types,
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("disable enabled job definitions except list", error)
    })?;

    parse_job_type_rows(rows)
}

fn job_types_absent_from_catalog(
    scope_job_types: &[JobTypeName],
    catalog: &BTreeSet<&str>,
) -> Vec<String> {
    scope_job_types
        .iter()
        .map(JobTypeName::as_str)
        .filter(|name| !catalog.contains(name))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(str::to_owned)
        .collect()
}

async fn prepare_definition_disable_critical_section_tx(
    tx: &mut DbTx<'_>,
) -> std::result::Result<(), JobDefinitionCatalogSyncError> {
    schedule_definition_guard::cap_definition_disable_statement_timeout_tx(tx)
        .await
        .map_err(|error| {
            JobDefinitionCatalogSyncError::CriticalSectionTimeoutFailure(Box::new(error))
        })?;
    schedule_definition_guard::lock_schedules_then_definitions_tx(
        tx,
        GuardLockContext::DefinitionDisable,
    )
    .await
    .map_err(|error| match error {
        ScheduleDefinitionLockError::Schedule(error) => {
            JobDefinitionCatalogSyncError::ScheduleLockFailure(Box::new(error))
        }
        ScheduleDefinitionLockError::Definition(error) => {
            JobDefinitionCatalogSyncError::DefinitionLockFailure(Box::new(error))
        }
    })
}

async fn reject_active_schedules_tx(
    tx: &mut DbTx<'_>,
    job_types: ScheduleJobTypes<'_>,
) -> std::result::Result<(), JobDefinitionCatalogSyncError> {
    let reference = schedule_definition_guard::find_active_schedule_for_job_types_tx(tx, job_types)
        .await
        .map_err(|error| JobDefinitionCatalogSyncError::ScheduleCheckFailure(Box::new(error)))?;
    match (reference, job_types) {
        (None, _) => Ok(()),
        (Some(reference), ScheduleJobTypes::Disabled(_)) => {
            Err(JobDefinitionCatalogSyncError::ActiveScheduleForDisabledJobType(reference))
        }
        (Some(reference), ScheduleJobTypes::Absent(_)) => {
            Err(JobDefinitionCatalogSyncError::ActiveScheduleForAbsentJobType(reference))
        }
    }
}

fn parse_job_type_rows(rows: Vec<String>) -> Result<Vec<JobTypeName>> {
    let mut job_types = rows
        .into_iter()
        .map(parse_job_type_name)
        .collect::<Result<Vec<_>>>()?;
    job_types.sort();
    Ok(job_types)
}

fn validate_non_empty_job_types<T>(context: &'static str, job_types: &[T]) -> Result<()> {
    if job_types.is_empty() {
        return Err(Error::QueryError(QueryError::from_classified(
            QueryErrorCategory::Validation,
            "job_definition.empty_job_type_list",
            "Job type list must not be empty.",
            format!("{context}: job type list must not be empty"),
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use runledger_core::jobs::{JobType, JobTypeName};

    use super::{
        CatalogScope, DefinitionCatalogSync, JobDefinitionCatalogSyncError,
        JobDefinitionCatalogSyncMode, JobDefinitionUpsert, job_types_absent_from_catalog,
    };

    fn job_types(values: &[&str]) -> Vec<JobTypeName> {
        values
            .iter()
            .map(|value| JobTypeName::new(*value).expect("valid job type"))
            .collect()
    }

    fn definition(job_type: &str, is_enabled: bool) -> JobDefinitionUpsert<'_> {
        JobDefinitionUpsert {
            job_type: JobType::new(job_type),
            version: 1,
            max_attempts: 3,
            default_timeout_seconds: 300,
            default_priority: 0,
            is_enabled,
        }
    }

    #[test]
    fn exact_and_additive_sync_keep_distinct_disable_filters() {
        let definitions = [
            definition("gamma", false),
            definition("alpha", false),
            definition("beta", true),
            definition("gamma", false),
        ];
        let scope = job_types(&["beta", "missing", "gamma", "missing"]);
        let preserve = JobDefinitionCatalogSyncMode::PreserveExistingEnabledForEnabledDefinitions;
        let additive =
            DefinitionCatalogSync::prepare(&definitions, CatalogScope::Additive(preserve))
                .expect("valid additive sync");
        let exact = DefinitionCatalogSync::prepare(&definitions, CatalogScope::Exact(&scope))
            .expect("valid exact sync");
        assert_eq!(additive.mode, preserve);
        assert_eq!(
            exact.mode,
            JobDefinitionCatalogSyncMode::RestoreCatalogEnabledState
        );
        assert_eq!(additive.disabled_job_types, ["alpha", "gamma", "gamma"]);
        assert_eq!(exact.disabled_job_types, additive.disabled_job_types);
        assert!(additive.absent_job_types.is_empty());
        assert_eq!(exact.absent_job_types, ["missing"]);
    }

    #[test]
    fn exact_inspection_precedes_empty_scope_validation() {
        let mode = JobDefinitionCatalogSyncMode::RestoreCatalogEnabledState;
        for enabled in [true, false] {
            let definitions = [definition("  ", enabled)];
            assert!(matches!(
                DefinitionCatalogSync::prepare(&definitions, CatalogScope::Exact(&[])),
                Err(JobDefinitionCatalogSyncError::DefinitionInspectFailure(_))
            ));
            let additive =
                DefinitionCatalogSync::prepare(&definitions, CatalogScope::Additive(mode));
            if enabled {
                assert!(additive.is_ok());
            } else {
                assert!(matches!(
                    additive,
                    Err(JobDefinitionCatalogSyncError::DefinitionInspectFailure(_))
                ));
            }
        }
    }

    #[test]
    fn absent_job_types_are_empty_when_catalog_covers_scope() {
        let scope = job_types(&["jobs.test.alpha", "jobs.test.beta"]);
        let catalog = BTreeSet::from(["jobs.test.alpha", "jobs.test.beta"]);

        assert!(job_types_absent_from_catalog(&scope, &catalog).is_empty());
    }

    #[test]
    fn absent_job_types_capture_partial_and_all_absent_scopes_deterministically() {
        let scope = job_types(&[
            "jobs.test.gamma",
            "jobs.test.alpha",
            "jobs.test.beta",
            "jobs.test.gamma",
        ]);
        let partial_catalog = BTreeSet::from(["jobs.test.beta"]);

        assert_eq!(
            job_types_absent_from_catalog(&scope, &partial_catalog),
            ["jobs.test.alpha", "jobs.test.gamma"]
        );
        assert_eq!(
            job_types_absent_from_catalog(&scope, &BTreeSet::new()),
            ["jobs.test.alpha", "jobs.test.beta", "jobs.test.gamma"]
        );
    }
}
