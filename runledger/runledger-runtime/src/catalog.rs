//! Catalog-backed startup API for keeping handlers, job definitions, schedules, and workflow
//! steps aligned via [`JobCatalog`]. Use `sync_schedules_exact` / `sync_schedules_exact_with`
//! only for deployment-owned scopes; exact sync takes a bounded table lock.

mod bindings;
mod error;
mod inputs;
mod registration;
mod schedule_spec;
mod sync;
mod sync_schedules;
mod types;
mod workflow;

pub use bindings::JobBindingError;
pub use error::CatalogError;
pub use inputs::{CatalogJobEnqueueInput, CatalogJobScheduleInput};
pub use schedule_spec::CatalogJobScheduleSpec;
pub use types::{
    JobCatalog, JobCatalogDefaults, JobCatalogDefinitionOverrides, JobCatalogExactSyncReport,
    JobCatalogScheduleSyncReport, JobCatalogScheduleSyncScope, JobCatalogSyncReport,
    JobCatalogSyncScope,
};
pub use workflow::CatalogWorkflowDagBuilder;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_logs::{LogBuffer, capture_logs};
    use async_trait::async_trait;
    use runledger_core::jobs::{
        JobCompletion, JobContext, JobFailure, JobHandler, JobType, WorkflowBuildError,
    };
    use runledger_test_support::{
        setup_ephemeral_pool_with_untracked_migrations as setup_ephemeral_pool,
        teardown_ephemeral_pool,
    };
    use serde_json::Value;
    use serde_json::json;

    struct StaticHandler(&'static str);

    #[async_trait]
    impl JobHandler for StaticHandler {
        fn job_type(&self) -> JobType<'static> {
            JobType::new(self.0)
        }

        async fn execute(
            &self,
            _context: JobContext,
            _payload: Value,
        ) -> Result<JobCompletion, JobFailure> {
            Ok(JobCompletion::success())
        }
    }

    struct BlankHandler;

    #[async_trait]
    impl JobHandler for BlankHandler {
        fn job_type(&self) -> JobType<'static> {
            JobType::new("   ")
        }

        async fn execute(
            &self,
            _context: JobContext,
            _payload: Value,
        ) -> Result<JobCompletion, JobFailure> {
            Ok(JobCompletion::success())
        }
    }

    #[test]
    fn rejects_blank_handler_job_type() {
        let error = JobCatalog::new()
            .try_handler(BlankHandler)
            .expect_err("blank handler job type");
        assert!(matches!(
            error,
            CatalogError::InvalidHandlerJobType {
                handler_job_type,
                source: runledger_core::jobs::IdentifierValidationError::BlankJobType,
            } if handler_job_type == "   "
        ));
    }

    #[test]
    fn rejects_duplicate_job_type() {
        let error = JobCatalog::new()
            .try_handler(StaticHandler("jobs.dup"))
            .expect("first registration")
            .try_handler(StaticHandler("jobs.dup"))
            .expect_err("duplicate job type");
        assert!(matches!(error, CatalogError::DuplicateJobType { .. }));
    }

    #[test]
    fn to_registry_preserves_handlers_and_retry_overrides() {
        let catalog = JobCatalog::new()
            .handler(StaticHandler("jobs.test"))
            .try_retry_delay_override("jobs.test", "job.test.wait", 42)
            .expect("retry override");
        let registry = catalog.to_registry();
        assert!(registry.get(JobType::new("jobs.test")).is_some());
        assert_eq!(
            registry.retry_delay_override(JobType::new("jobs.test"), "job.test.wait"),
            Some(42)
        );
    }

    #[test]
    fn retry_override_rejects_unknown_job_type() {
        let error = JobCatalog::new()
            .try_retry_delay_override("jobs.missing", "job.test.wait", 42)
            .expect_err("unknown job type");
        assert!(matches!(error, CatalogError::UnknownJobType { .. }));
    }

    #[test]
    fn retry_override_validates_job_type_before_override_values() {
        let error = JobCatalog::new()
            .try_retry_delay_override("jobs.missing", "   ", 0)
            .expect_err("unknown job type");
        assert!(matches!(error, CatalogError::UnknownJobType { .. }));
    }

    #[test]
    fn retry_override_rejects_blank_failure_code() {
        let error = JobCatalog::new()
            .handler(StaticHandler("jobs.test"))
            .try_retry_delay_override("jobs.test", "   ", 42)
            .expect_err("blank failure code");
        assert!(matches!(error, CatalogError::InvalidFailureCode));
    }

    #[test]
    fn retry_override_rejects_non_positive_delay() {
        let error = JobCatalog::new()
            .handler(StaticHandler("jobs.test"))
            .try_retry_delay_override("jobs.test", "job.test.wait", 0)
            .expect_err("invalid retry delay");
        assert!(matches!(error, CatalogError::InvalidRetryDelay));
    }

    #[test]
    fn exact_sync_scope_rejects_blank_job_type() {
        let error = JobCatalogSyncScope::job_type("   ").expect_err("blank exact sync job type");
        assert!(matches!(
            error,
            CatalogError::InvalidExactSyncScopeJobType {
                job_type,
                source: runledger_core::jobs::IdentifierValidationError::BlankJobType,
            } if job_type == "   "
        ));
    }

    #[test]
    fn exact_sync_scope_rejects_empty_job_type_list() {
        let error = JobCatalogSyncScope::job_types(Vec::<String>::new())
            .expect_err("empty exact sync scope");
        assert!(matches!(error, CatalogError::InvalidExactSyncScope));
    }

    #[test]
    fn job_enqueue_rejects_unknown_job_type() {
        let catalog = JobCatalog::new();
        let error = catalog
            .job_enqueue(&CatalogJobEnqueueInput {
                job_type: "jobs.missing",
                organization_id: None,
                payload: &json!({}),
                priority: None,
                max_attempts: None,
                timeout_seconds: None,
                next_run_at: None,
                idempotency_key: None,
                stage: None,
            })
            .expect_err("unknown job type");
        assert!(matches!(error, CatalogError::UnknownJobType { .. }));
    }

    #[test]
    fn job_enqueue_rejects_disabled_catalog_defaults() {
        let catalog = JobCatalog::new()
            .handler(StaticHandler("jobs.test"))
            .defaults(JobCatalogDefaults::new().enabled(false));
        let error = catalog
            .job_enqueue(&CatalogJobEnqueueInput {
                job_type: "jobs.test",
                organization_id: None,
                payload: &json!({}),
                priority: None,
                max_attempts: None,
                timeout_seconds: None,
                next_run_at: None,
                idempotency_key: None,
                stage: None,
            })
            .expect_err("disabled job type");
        assert!(matches!(error, CatalogError::DisabledJobType { .. }));
    }

    #[test]
    fn job_enqueue_rejects_disabled_job_definition_overrides() {
        let catalog = JobCatalog::new().handler_with_definition_overrides(
            StaticHandler("jobs.test"),
            JobCatalogDefinitionOverrides::new().enabled(false),
        );
        let error = catalog
            .job_enqueue(&CatalogJobEnqueueInput {
                job_type: "jobs.test",
                organization_id: None,
                payload: &json!({}),
                priority: None,
                max_attempts: None,
                timeout_seconds: None,
                next_run_at: None,
                idempotency_key: None,
                stage: None,
            })
            .expect_err("disabled job type");
        assert!(matches!(error, CatalogError::DisabledJobType { .. }));
    }

    #[test]
    fn job_definition_overrides_take_precedence_over_disabled_catalog_defaults() {
        let catalog = JobCatalog::new()
            .handler_with_definition_overrides(
                StaticHandler("jobs.test"),
                JobCatalogDefinitionOverrides::new().enabled(true),
            )
            .defaults(JobCatalogDefaults::new().enabled(false));
        let payload = json!({});
        let enqueue = catalog
            .job_enqueue(&CatalogJobEnqueueInput {
                job_type: "jobs.test",
                organization_id: None,
                payload: &payload,
                priority: None,
                max_attempts: None,
                timeout_seconds: None,
                next_run_at: None,
                idempotency_key: None,
                stage: None,
            })
            .expect("job-specific enabled override should win");
        assert_eq!(enqueue.job_type.as_str(), "jobs.test");
    }

    #[test]
    fn job_schedule_accepts_enabled_job_definition_override() {
        let catalog = JobCatalog::new()
            .handler_with_definition_overrides(
                StaticHandler("jobs.test"),
                JobCatalogDefinitionOverrides::new().enabled(true),
            )
            .defaults(JobCatalogDefaults::new().enabled(false));
        let payload = json!({});
        let schedule = catalog
            .job_schedule(&CatalogJobScheduleInput {
                name: "jobs.test.schedule",
                job_type: "jobs.test",
                organization_id: None,
                payload_template: &payload,
                cron_expr: "0 * * * * *",
                is_active: true,
                next_fire_at: chrono::Utc::now(),
                max_jitter_seconds: 0,
            })
            .expect("job-specific enabled override should win");
        assert_eq!(schedule.job_type.as_str(), "jobs.test");
    }

    #[test]
    fn try_schedule_rejects_invalid_cron_before_database() {
        let catalog = JobCatalog::new().handler(StaticHandler("jobs.test"));
        let payload = json!({});
        let error = catalog
            .try_schedule(CatalogJobScheduleSpec {
                name: "jobs.test.schedule",
                job_type: "jobs.test",
                cron_expr: "not a cron expression",
                payload_template: &payload,
                is_active: true,
                organization_id: None,
                max_jitter_seconds: 0,
                next_fire_at: None,
            })
            .expect_err("invalid cron");
        assert!(matches!(
            error,
            CatalogError::InvalidScheduleSpec {
                field: "cron_expr",
                ..
            }
        ));
    }

    #[test]
    fn try_schedule_rejects_excessive_jitter_before_database() {
        let catalog = JobCatalog::new().handler(StaticHandler("jobs.test"));
        let payload = json!({});
        let error = catalog
            .try_schedule(CatalogJobScheduleSpec {
                name: "jobs.test.schedule",
                job_type: "jobs.test",
                cron_expr: "0 * * * * *",
                payload_template: &payload,
                is_active: true,
                organization_id: None,
                max_jitter_seconds: 86_401,
                next_fire_at: None,
            })
            .expect_err("excessive jitter");
        assert!(matches!(
            error,
            CatalogError::InvalidScheduleSpec {
                field: "max_jitter_seconds",
                ..
            }
        ));
    }

    #[test]
    fn schedule_sync_scope_uses_registered_schedule_names() {
        let payload = json!({});
        let catalog = JobCatalog::new()
            .handler(StaticHandler("jobs.test"))
            .schedule(CatalogJobScheduleSpec {
                name: "jobs.test.hourly",
                job_type: "jobs.test",
                cron_expr: "0 0 * * * *",
                payload_template: &payload,
                is_active: true,
                organization_id: None,
                max_jitter_seconds: 0,
                next_fire_at: None,
            })
            .schedule(CatalogJobScheduleSpec {
                name: "jobs.test.daily",
                job_type: "jobs.test",
                cron_expr: "0 0 0 * * *",
                payload_template: &payload,
                is_active: true,
                organization_id: None,
                max_jitter_seconds: 0,
                next_fire_at: None,
            });

        let scope = catalog
            .schedule_sync_scope()
            .expect("registered schedules should build scope");
        assert_eq!(
            scope,
            JobCatalogScheduleSyncScope::schedule_names(["jobs.test.daily", "jobs.test.hourly"])
                .expect("expected scope")
        );
    }

    #[tokio::test]
    async fn schedule_sync_warns_once_about_a_disabled_job_definition() {
        let (pool, database) = setup_ephemeral_pool("catalog_disabled_warning", 2).await;
        let payload = json!({ "note": "private-template" });
        let spec = |name, job_type| CatalogJobScheduleSpec {
            name,
            job_type,
            cron_expr: "0 0 * * * *",
            payload_template: &payload,
            is_active: true,
            organization_id: None,
            max_jitter_seconds: 0,
            next_fire_at: None,
        };
        let catalog = JobCatalog::new()
            .handler(StaticHandler("jobs.paused"))
            .handler(StaticHandler("jobs.running"))
            .schedule(spec("paused.hourly", "jobs.paused"))
            .schedule(spec("running.hourly", "jobs.running"));
        catalog.sync_definitions(&pool).await.expect("definitions");
        sqlx::query("UPDATE job_definitions SET is_enabled = false WHERE job_type = 'jobs.paused'")
            .execute(&pool)
            .await
            .expect("disable the definition");

        let log = LogBuffer::default();
        {
            let _capture = capture_logs(&log);
            catalog.sync_schedules(&pool).await.expect("schedules");
        }
        let text = log.text();
        let warnings: Vec<_> = text
            .lines()
            .filter(|line| line.contains("job definition is disabled"))
            .collect();
        assert_eq!(warnings.len(), 1, "{text}");
        assert!(warnings[0].contains("WARN"), "{text}");
        assert!(
            warnings[0].contains(r#"schedule_name="paused.hourly" job_type=jobs.paused"#),
            "{text}"
        );
        assert!(!text.contains("private-template"), "{text}");
        teardown_ephemeral_pool(pool, database).await;
    }

    #[test]
    fn schedule_sync_scope_rejects_empty_registered_schedule_set() {
        let error = JobCatalog::new()
            .handler(StaticHandler("jobs.test"))
            .schedule_sync_scope()
            .expect_err("empty schedule scope");
        assert!(matches!(error, CatalogError::InvalidExactScheduleSyncScope));
    }

    #[test]
    fn definition_overrides_apply_after_job_registration() {
        let catalog = JobCatalog::new()
            .handler(StaticHandler("jobs.test"))
            .definition_overrides(
                "jobs.test",
                JobCatalogDefinitionOverrides::new().enabled(true),
            )
            .defaults(JobCatalogDefaults::new().enabled(false));
        let payload = json!({});
        let enqueue = catalog
            .job_enqueue(&CatalogJobEnqueueInput {
                job_type: "jobs.test",
                organization_id: None,
                payload: &payload,
                priority: None,
                max_attempts: None,
                timeout_seconds: None,
                next_run_at: None,
                idempotency_key: None,
                stage: None,
            })
            .expect("post-registration override should apply");
        assert_eq!(enqueue.job_type.as_str(), "jobs.test");
    }

    #[test]
    fn definition_overrides_reject_unknown_job_type() {
        let error = JobCatalog::new()
            .try_definition_overrides(
                "jobs.missing",
                JobCatalogDefinitionOverrides::new().enabled(true),
            )
            .expect_err("unknown job type");
        assert!(matches!(error, CatalogError::UnknownJobType { .. }));
    }

    #[test]
    fn definition_overrides_reject_invalid_job_type() {
        let error = JobCatalog::new()
            .handler(StaticHandler("jobs.test"))
            .try_definition_overrides("   ", JobCatalogDefinitionOverrides::new().enabled(true))
            .expect_err("invalid job type");
        assert!(matches!(error, CatalogError::InvalidJobType { .. }));
    }

    #[test]
    fn try_definition_overrides_reject_invalid_values() {
        let error = JobCatalog::new()
            .handler(StaticHandler("jobs.test"))
            .try_definition_overrides(
                "jobs.test",
                JobCatalogDefinitionOverrides::new().max_attempts(0),
            )
            .expect_err("invalid override");
        assert!(matches!(
            error,
            CatalogError::InvalidJobDefinitionValue {
                job_type,
                field: "max_attempts",
            } if job_type == "jobs.test"
        ));
    }

    #[test]
    fn workflow_dag_propagates_blank_step_key_error() {
        let catalog = JobCatalog::new().handler(StaticHandler("jobs.test"));
        let error = catalog
            .workflow_dag("workflow.test", &json!({}))
            .job("   ", "jobs.test", &json!({}))
            .expect_err("blank step key");
        assert!(matches!(
            error,
            CatalogError::WorkflowBuild(WorkflowBuildError::BlankStepKey { .. })
        ));
    }

    #[test]
    fn workflow_dag_propagates_unknown_dependency_error() {
        let catalog = JobCatalog::new().handler(StaticHandler("jobs.test"));
        let error = catalog
            .workflow_dag("workflow.test", &json!({}))
            .job("first", "jobs.test", &json!({}))
            .expect("first step")
            .after_success("missing", ["first"])
            .expect_err("unknown dependency target");
        assert!(matches!(
            error,
            CatalogError::WorkflowBuild(WorkflowBuildError::UnknownStepKey { .. })
        ));
    }

    #[test]
    fn workflow_dag_propagates_empty_workflow_error() {
        let catalog = JobCatalog::new();
        let error = catalog
            .workflow_dag("workflow.test", &json!({}))
            .try_build()
            .expect_err("empty workflow");
        assert!(matches!(
            error,
            CatalogError::WorkflowBuild(WorkflowBuildError::EmptySteps)
        ));
    }
}
