//! Direct-job worker execution, promotion, catalog sync and scheduled dispatch.

use super::policy::{Composition, PublicPolicy};
use super::schema;
use super::support::{Fixture, Result, quote, require, require_denied, require_within_policy};
use batter::runledger::RunledgerDatabase;
use batter::runledger::grants::RunledgerOperation;
use batter::runledger::native::core::jobs::{JobFailureKind, JobType, JobTypeName};
use batter::runledger::native::postgres::jobs::{
    self, JobCompletionUpdate, JobContinuationUpdate, JobDefinitionUpsert, JobEnqueue,
    JobFailureUpdate, JobLeaseIdentity, JobOrdinaryProgressUpdate, JobQueueRecord,
    JobRunningUpdate,
};
use serde_json::Value;
use std::time::Duration;

const JOB_TYPE: &str = "batter.grants.direct";
const RESOURCE_JOB_TYPE: &str = "batter.grants.resource";
const SCHEDULE: &str = "grants-schedule";
const RETIRED_SCHEDULE: &str = "grants-retired";

/// Which native claim path a case exercises.
#[derive(Clone, Copy)]
enum ClaimKind {
    Direct,
    Prestart,
}

/// Claim one exact job, waiting for the scheduled eligibility the previous
/// transition set rather than assuming the job is claimable the instant its
/// status becomes `PENDING`. A retry's `next_run_at` is its completion time plus
/// the policy delay, and the native claim excludes future-dated jobs, so only a
/// bounded wait makes this independent of how fast the connection answers.
/// Privilege failures still surface immediately, because the claim itself errors.
async fn claim_job(
    pool: &sqlx::PgPool,
    kind: ClaimKind,
    job: uuid::Uuid,
    lease_seconds: i32,
    worker_id: &str,
) -> Result<JobQueueRecord> {
    for _ in 0..100 {
        let claimed = match kind {
            ClaimKind::Direct => jobs::claim_jobs(pool, worker_id, lease_seconds, 10).await?,
            ClaimKind::Prestart => {
                jobs::claim_prestart_jobs(pool, worker_id, lease_seconds, 10).await?
            }
        };
        if let Some(record) = claimed.into_iter().find(|record| record.id == job) {
            return Ok(record);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err(super::support::fail(&format!(
        "job {job} never became claimable"
    )))
}

fn definition(job_type: &str) -> JobDefinitionUpsert<'_> {
    JobDefinitionUpsert {
        job_type: JobType::new(job_type),
        version: 1,
        max_attempts: 2,
        default_timeout_seconds: 60,
        default_priority: 100,
        is_enabled: true,
    }
}

fn submission<'a>(job_type: &'a str, payload: &'a Value) -> JobEnqueue<'a> {
    JobEnqueue {
        job_type: JobType::new(job_type),
        organization_id: None,
        payload,
        priority: None,
        max_attempts: None,
        timeout_seconds: None,
        next_run_at: None,
        idempotency_key: None,
        stage: None,
    }
}

/// Register the two job definitions as the schema owner.
async fn register_definitions(owner: &RunledgerDatabase) -> Result {
    let mut transaction = owner.pool().begin().await?;
    for job_type in [JOB_TYPE, RESOURCE_JOB_TYPE] {
        jobs::upsert_job_definition_tx(&mut transaction, &definition(job_type)).await?;
    }
    transaction.commit().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a dedicated disposable PostgreSQL 18 cluster through BATTER_SQLX_ADMIN_URL"]
#[expect(
    clippy::too_many_lines,
    reason = "one live scenario keeps its steps in execution order"
)]
async fn the_direct_job_worker_runs_every_selected_lifecycle_path() -> Result {
    Fixture::run(async |fixture| {
        schema::install(fixture).await?;
        let jobs_schema = fixture.names.jobs.clone();
        let owner = fixture.names.owner.clone();
        let owner_database = schema::runledger_database(fixture, &owner, &jobs_schema, 2)?;
        register_definitions(&owner_database).await?;

        let role = Composition::new(PublicPolicy::Deny)
            .with_jobs(&jobs_schema, &[RunledgerOperation::DirectJobExecution])
            .compile()?;
        let login = fixture.login("worker", &role).await?;
        let probe = fixture.pool(&login, &[&jobs_schema]).await?;
        require_within_policy(&probe, &role).await?;
        let worker_database = schema::runledger_database(fixture, &login, &jobs_schema, 4)?;
        let worker = worker_database.pool();
        let payload = serde_json::json!({"direct": true});

        // Success: claim, start, heartbeat, progress, checkpoint, finish.
        let success_id = jobs::enqueue_job(owner_database.pool(), &submission(JOB_TYPE, &payload))
            .await?;
        let claim = claim_job(worker, ClaimKind::Direct, success_id, 60, "grants-worker").await?;
        jobs::mark_job_running(
            worker,
            claim.id,
            claim.run_number,
            claim.attempt(),
            "grants-worker",
            &JobRunningUpdate {
                progress_done: Some(0),
                progress_total: Some(2),
                checkpoint: Some(&payload),
            },
        )
        .await?;
        jobs::heartbeat_job(worker, claim.id, claim.run_number, claim.attempt(), "grants-worker", 60)
            .await?;
        jobs::update_job_ordinary_progress(
            worker,
            claim.id,
            claim.run_number,
            claim.attempt(),
            "grants-worker",
            &JobOrdinaryProgressUpdate {
                progress_done: Some(1),
                progress_total: Some(2),
                checkpoint: Some(&payload),
            },
        )
        .await?;
        jobs::complete_job_success(
            worker,
            claim.id,
            claim.run_number,
            claim.attempt(),
            "grants-worker",
            Some(&JobCompletionUpdate {
                progress_done: Some(2),
                progress_total: Some(2),
                checkpoint: None,
                output: Some(&payload),
            }),
        )
        .await?;
        require_status(&probe, &jobs_schema, success_id, "SUCCEEDED").await?;

        // A handler continuation is an ordinary completion: it closes the live
        // lease and advances the job to a further run that the same login claims.
        let continued_id =
            jobs::enqueue_job(owner_database.pool(), &submission(JOB_TYPE, &payload)).await?;
        let claim =
            claim_job(worker, ClaimKind::Direct, continued_id, 60, "grants-worker").await?;
        let outcome = jobs::complete_job_continuation_with_outcome(
            worker,
            claim.id,
            claim.run_number,
            claim.attempt(),
            "grants-worker",
            &JobContinuationUpdate {
                delay: Duration::ZERO,
                progress_done: Some(1),
                progress_total: Some(3),
                checkpoint: Some(&payload),
            },
        )
        .await?;
        require!(
            outcome.next_run_number == claim.run_number + 1,
            &format!("continuation did not advance the run: {outcome:?}"),
        )?;
        require_status(&probe, &jobs_schema, continued_id, "PENDING").await?;
        let claim =
            claim_job(worker, ClaimKind::Direct, continued_id, 60, "grants-worker").await?;
        jobs::complete_job_success(
            worker,
            claim.id,
            claim.run_number,
            claim.attempt(),
            "grants-worker",
            None,
        )
        .await?;
        require_status(&probe, &jobs_schema, continued_id, "SUCCEEDED").await?;

        // Retry then terminal failure with its dead-letter write.
        let failing_id = jobs::enqueue_job(owner_database.pool(), &submission(JOB_TYPE, &payload))
            .await?;
        for expected in ["PENDING", "DEAD_LETTERED"] {
            let claim =
                claim_job(worker, ClaimKind::Direct, failing_id, 60, "grants-worker").await?;
            jobs::complete_job_failure(
                worker,
                claim.id,
                claim.run_number,
                claim.attempt(),
                "grants-worker",
                &JobFailureUpdate::new(
                    JobFailureKind::Retryable,
                    "grants.failed",
                    "retained failure",
                    Some(1),
                ),
            )
            .await?;
            require_status(&probe, &jobs_schema, failing_id, expected).await?;
        }
        let dead_lettered: i64 = scalar(
            &probe,
            format!(
                "SELECT count(*) FROM {}.job_dead_letters WHERE job_id = '{failing_id}'",
                quote(&jobs_schema)
            ),
        )
        .await?;
        require!(dead_lettered == 1, "no dead-letter row was written")?;

        // Releasing an unstarted claim deletes its attempt row.
        let released_id = jobs::enqueue_job(owner_database.pool(), &submission(JOB_TYPE, &payload))
            .await?;
        // Only a worker prestart claim can be released as unstarted, which is the
        // path that follows a failed RUNNING persistence.
        let claim =
            claim_job(worker, ClaimKind::Prestart, released_id, 60, "grants-worker").await?;
        jobs::release_unstarted_job_claim(
            worker,
            JobLeaseIdentity::new(claim.id, claim.run_number, claim.attempt(), "grants-worker"),
            "grants.release",
            1,
        )
        .await?;
        let attempts: i64 = scalar(
            &probe,
            format!(
                "SELECT count(*) FROM {}.job_attempts WHERE job_id = '{released_id}'",
                quote(&jobs_schema)
            ),
        )
        .await?;
        require!(attempts == 0, "the unstarted claim's attempt row survived")?;

        // Execution resource claims are acquired and released by the trigger.
        let resource_id = jobs::enqueue_job_with_execution_resource(
            owner_database.pool(),
            &submission(RESOURCE_JOB_TYPE, &payload),
            "grants-resource",
        )
        .await?
        .job_id;
        let claim =
            claim_job(worker, ClaimKind::Direct, resource_id, 60, "grants-worker").await?;
        let held: i64 = scalar(
            &probe,
            format!(
                "SELECT count(*) FROM {}.job_execution_resource_claims WHERE resource_key = 'grants-resource'",
                quote(&jobs_schema)
            ),
        )
        .await?;
        require!(held == 1, "no execution resource claim was recorded")?;
        jobs::complete_job_success(
            worker,
            claim.id,
            claim.run_number,
            claim.attempt(),
            "grants-worker",
            None,
        )
        .await?;
        let released: i64 = scalar(
            &probe,
            format!(
                "SELECT count(*) FROM {}.job_execution_resource_claims WHERE resource_key = 'grants-resource'",
                quote(&jobs_schema)
            ),
        )
        .await?;
        require!(
            released == 0,
            "the installed release trigger could not delete the resource claim",
        )?;

        // Reaping an expired lease is the worker's own authority.
        let reaped_id = jobs::enqueue_job(owner_database.pool(), &submission(JOB_TYPE, &payload))
            .await?;
        let _reaping_claim =
            claim_job(worker, ClaimKind::Direct, reaped_id, 1, "grants-reaper").await?;
        tokio::time::sleep(Duration::from_millis(1_300)).await;
        // Reaping always runs its bounded coordination cleanup, whose failures are
        // diagnostics rather than errors, so assert on the detailed result.
        let reaped = jobs::reap_expired_leases_with_diagnostics(worker, 10, 1).await?;
        require!(
            reaped.summary.processed >= 1,
            "the reaper processed no expired lease",
        )?;
        require!(
            reaped.cleanup_errors.is_empty(),
            &format!("the reaper retained cleanup errors: {:?}", reaped.cleanup_errors),
        )?;
        require!(
            reaped.deferred_row_errors.is_empty(),
            &format!("the reaper deferred rows: {:?}", reaped.deferred_row_errors),
        )?;

        // Authority the reviewed worker inventory excludes.
        for forbidden in [
            format!("DELETE FROM {}.job_events", quote(&jobs_schema)),
            format!("DELETE FROM {}.job_queue", quote(&jobs_schema)),
            format!("SELECT 1 FROM {}.job_logs", quote(&jobs_schema)),
            format!("DELETE FROM {}.job_logs", quote(&jobs_schema)),
            format!(
                "INSERT INTO {}.workflow_runs (workflow_type) VALUES ('x')",
                quote(&jobs_schema)
            ),
            format!(
                "INSERT INTO {}.job_definitions (job_type) VALUES ('x')",
                quote(&jobs_schema)
            ),
            format!("SELECT enqueue_request FROM {}.job_queue", quote(&jobs_schema)),
        ] {
            require_denied(&probe, &forbidden).await?;
        }
        fixture.track(owner_database.pool().clone());
        fixture.track(worker.clone());
        Ok(())
    })
    .await
}

async fn require_status(
    pool: &sqlx::PgPool,
    schema: &str,
    job: uuid::Uuid,
    expected: &str,
) -> Result {
    let observed: String = scalar(
        pool,
        format!(
            "SELECT status::text FROM {}.job_queue WHERE id = '{job}'",
            quote(schema)
        ),
    )
    .await?;
    require!(
        observed == expected,
        &format!("job {job} is {observed}, expected {expected}"),
    )
}

async fn scalar<T>(pool: &sqlx::PgPool, sql: String) -> Result<T>
where
    T: for<'a> sqlx::Decode<'a, sqlx::Postgres> + sqlx::Type<sqlx::Postgres> + Send + Unpin,
{
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_one(pool)
        .await?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a dedicated disposable PostgreSQL 18 cluster through BATTER_SQLX_ADMIN_URL"]
#[expect(
    clippy::too_many_lines,
    reason = "one live scenario keeps its steps in execution order"
)]
async fn promotion_catalog_disable_and_due_scheduled_dispatch_run_under_their_selections() -> Result
{
    Fixture::run(async |fixture| {
        schema::install(fixture).await?;
        let jobs_schema = fixture.names.jobs.clone();
        let owner = fixture.names.owner.clone();
        let owner_database = schema::runledger_database(fixture, &owner, &jobs_schema, 2)?;
        register_definitions(&owner_database).await?;

        // Each group gets its own login. A combined role would let one
        // selection's grants satisfy another's statements, so a missing
        // requirement in the narrower selection would not surface here.
        let group = |operation| {
            Composition::new(PublicPolicy::Deny)
                .with_jobs(&jobs_schema, std::slice::from_ref(&operation))
                .compile()
        };
        let catalog_role = group(RunledgerOperation::CatalogSync)?;
        let promotion_role = group(RunledgerOperation::IntentPromotion)?;
        let dispatch_role = group(RunledgerOperation::ScheduledDispatch)?;
        let catalog_login = fixture.login("catalog", &catalog_role).await?;
        let promotion_login = fixture.login("promoter", &promotion_role).await?;
        let dispatch_login = fixture.login("dispatcher", &dispatch_role).await?;
        let probe = fixture.pool(&catalog_login, &[&jobs_schema]).await?;
        let promotion_probe = fixture.pool(&promotion_login, &[&jobs_schema]).await?;
        let dispatch_probe = fixture.pool(&dispatch_login, &[&jobs_schema]).await?;
        require_within_policy(&probe, &catalog_role).await?;
        require_within_policy(&promotion_probe, &promotion_role).await?;
        require_within_policy(&dispatch_probe, &dispatch_role).await?;
        let database = schema::runledger_database(fixture, &catalog_login, &jobs_schema, 2)?;
        let promotion_database =
            schema::runledger_database(fixture, &promotion_login, &jobs_schema, 2)?;
        let dispatch_database =
            schema::runledger_database(fixture, &dispatch_login, &jobs_schema, 2)?;
        let payload = serde_json::json!({"orchestrated": true});

        // Catalog synchronization registers the catalog and disables exactly the
        // definitions absent from it.
        let mut transaction = database.pool().begin().await?;
        let report = jobs::sync_catalog_job_definitions_exact_tx(
            &mut transaction,
            &[definition(JOB_TYPE)],
            &[
                JobTypeName::new(JOB_TYPE)?,
                JobTypeName::new(RESOURCE_JOB_TYPE)?,
            ],
        )
        .await?;
        transaction.commit().await?;
        require!(
            report.disabled_absent_job_types.len() == 1,
            &format!("exact catalog disable did not report one job type: {report:?}"),
        )?;
        let enabled: bool = scalar(
            &probe,
            format!(
                "SELECT is_enabled FROM {}.job_definitions WHERE job_type = '{RESOURCE_JOB_TYPE}'",
                quote(&jobs_schema)
            ),
        )
        .await?;
        require!(!enabled, "the absent definition was not disabled")?;

        // The single-definition catalog upsert is the same selection's work, so
        // its conflict-update path runs under the restricted login too.
        let mut transaction = database.pool().begin().await?;
        let mut revised = definition(JOB_TYPE);
        revised.version = 2;
        jobs::upsert_job_definition_tx(&mut transaction, &revised).await?;
        transaction.commit().await?;
        let version: i32 = scalar(
            &probe,
            format!(
                "SELECT version FROM {}.job_definitions WHERE job_type = '{JOB_TYPE}'",
                quote(&jobs_schema)
            ),
        )
        .await?;
        require!(
            version == 2,
            &format!("the definition version is {version}"),
        )?;

        // Durable promotion of an intent recorded by another login.
        let mut owner_transaction = owner_database.pool().begin().await?;
        let intent = batter::runledger::native::postgres::jobs::JobEnqueueIntent::new(
            JobType::new(JOB_TYPE),
            &payload,
            "promoted-by-grants",
        );
        let _recorded = jobs::record_job_enqueue_intent_tx(&mut owner_transaction, &intent).await?;
        owner_transaction.commit().await?;
        let promotion = jobs::promote_job_enqueue_intents_for_types(
            promotion_database.pool(),
            &[JobType::new(JOB_TYPE)],
            10,
        )
        .await?;
        require!(
            promotion.total_promoted == 1,
            &format!("promotion did not enqueue the intent: {promotion:?}"),
        )?;

        // Schedule catalog synchronization under the same restricted login:
        // creation, the conflict-update path and the exact deactivation of a
        // schedule absent from the catalog.
        let now = chrono_now(&probe).await?;
        let upsert = |name, cron| jobs::JobScheduleUpsert {
            name,
            job_type: JobType::new(JOB_TYPE),
            organization_id: None,
            payload_template: &payload,
            cron_expr: cron,
            is_active: true,
            next_fire_at: now,
            max_jitter_seconds: 0,
        };
        let schedule =
            jobs::upsert_job_schedule(database.pool(), &upsert(SCHEDULE, "0 * * * * *")).await?;
        let _retired =
            jobs::upsert_job_schedule(database.pool(), &upsert(RETIRED_SCHEDULE, "0 * * * * *"))
                .await?;
        let mut transaction = database.pool().begin().await?;
        jobs::prepare_schedule_exact_sync_critical_section_tx(&mut transaction).await?;
        let synced = jobs::sync_catalog_job_schedules_tx(
            &mut transaction,
            &[jobs::JobScheduleCatalogSyncEntry {
                // A different cron expression exercises the upsert's conflict
                // update rather than only its insert.
                upsert: upsert(SCHEDULE, "30 * * * * *"),
            }],
        )
        .await?;
        let deactivated = jobs::deactivate_schedules_absent_from_names_tx(
            &mut transaction,
            &[SCHEDULE.to_owned(), RETIRED_SCHEDULE.to_owned()],
            &[SCHEDULE.to_owned()],
        )
        .await?;
        transaction.commit().await?;
        require!(
            synced.synced_schedule_names == [SCHEDULE.to_owned()],
            &format!("schedule sync reported {synced:?}"),
        )?;
        require!(
            deactivated == [RETIRED_SCHEDULE.to_owned()],
            &format!("exact schedule deactivation reported {deactivated:?}"),
        )?;
        let active: Vec<(String, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT name, is_active FROM {}.job_schedules ORDER BY name",
            quote(&jobs_schema)
        )))
        .fetch_all(&probe)
        .await?;
        require!(
            active
                == [
                    (RETIRED_SCHEDULE.to_owned(), false),
                    (SCHEDULE.to_owned(), true),
                ],
            &format!("schedule active state is {active:?}"),
        )?;

        // The synchronized schedule is still due, so the dispatch login claims
        // it, materializes its job and records the fire.
        let mut transaction = dispatch_database.pool().begin().await?;
        let due = jobs::claim_due_schedules_tx(&mut transaction, now, 10).await?;
        require!(
            due.iter().any(|record| record.id == schedule.id),
            "the due schedule was not claimable",
        )?;
        jobs::enqueue_job_tx(&mut transaction, &submission(JOB_TYPE, &payload)).await?;
        let marked = jobs::mark_schedule_fired_tx(
            &mut transaction,
            schedule.id,
            now,
            now + chrono::Duration::minutes(1),
        )
        .await?;
        transaction.commit().await?;
        require!(marked, "the fired schedule was not recorded")?;

        // Each selection is refused the others' authority, so the three logins
        // are genuinely narrower than their union.
        for (pool, forbidden) in [
            (
                &probe,
                format!("DELETE FROM {}.job_definitions", quote(&jobs_schema)),
            ),
            (
                &probe,
                format!("DELETE FROM {}.job_schedules", quote(&jobs_schema)),
            ),
            (
                &probe,
                format!("SELECT 1 FROM {}.job_enqueue_intents", quote(&jobs_schema)),
            ),
            (
                &probe,
                format!("SELECT 1 FROM {}.job_queue", quote(&jobs_schema)),
            ),
            (
                &promotion_probe,
                format!("SELECT 1 FROM {}.job_schedules", quote(&jobs_schema)),
            ),
            (
                &promotion_probe,
                format!(
                    "INSERT INTO {}.job_definitions (job_type) VALUES ('x')",
                    quote(&jobs_schema)
                ),
            ),
            (
                &dispatch_probe,
                format!("SELECT 1 FROM {}.job_enqueue_intents", quote(&jobs_schema)),
            ),
            (
                &dispatch_probe,
                format!(
                    "INSERT INTO {}.job_definitions (job_type) VALUES ('x')",
                    quote(&jobs_schema)
                ),
            ),
            (
                &dispatch_probe,
                format!("SELECT 1 FROM {}.job_attempts", quote(&jobs_schema)),
            ),
            (
                &dispatch_probe,
                format!("SELECT 1 FROM {}.job_dead_letters", quote(&jobs_schema)),
            ),
        ] {
            require_denied(pool, &forbidden).await?;
        }
        fixture.track(owner_database.pool().clone());
        fixture.track(database.pool().clone());
        fixture.track(promotion_database.pool().clone());
        fixture.track(dispatch_database.pool().clone());
        Ok(())
    })
    .await
}

async fn chrono_now(pool: &sqlx::PgPool) -> Result<chrono::DateTime<chrono::Utc>> {
    Ok(sqlx::query_scalar("SELECT now()").fetch_one(pool).await?)
}
