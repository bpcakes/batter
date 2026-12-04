use super::super::tests::bulkhead_testing::BulkheadTestExt;
use crate::delivery::worker::state::ProviderAcceptance;

use super::super::tests::{in_invocation, returned_failure};
use super::*;
use crate::delivery::{DeliveryService, OwnerId, SubmitDelivery};
use batter::runledger::test_support::HandlerInvocation;
use batter::{BoxError, admission::BulkheadCapacity, settings::SecretString};
use runledger_core::jobs::JobContext;
use serde_json::json;
use sqlx::postgres::PgPoolOptions;

mod before_factory;
mod confirmation;
mod fence;
mod invariant;
mod late;

/// Native budget of each probe invocation; its lock and lease waits stay well inside it.
const PROBE_BUDGET: Duration = Duration::from_secs(10);

async fn with_profiled<T, E>(
    pool: &PgPool,
    work: impl AsyncFnOnce(&runledger_postgres::RunledgerDatabase) -> Result<T, E>,
) -> Result<T, E> {
    let database = crate::database::low_level_configured(
        (*pool.connect_options()).clone(),
        pool.options().clone(),
    )
    .expect("test profile");
    let result = work(&database).await;
    database.pool().close().await;
    result
}

#[derive(thiserror::Error)]
#[error("provider state probe failed (cause retained)")]
struct Failure(#[source] BoxError);

impl std::fmt::Debug for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

fn finish<T>(body: Result<T, BoxError>, cleanup: Result<(), BoxError>) -> Result<T, BoxError> {
    Ok(batter::test_support::finish(
        body.map_err(Failure),
        cleanup.map_err(Failure),
    )?)
}

#[tokio::test]
async fn returned_storage_failure_retains_known_provider_delay() -> Result<(), BoxError> {
    let pool =
        PgPoolOptions::new().connect_lazy("postgres://fixture:fixture@127.0.0.1:9/fixture")?;
    let worker = worker(&pool)?;
    pool.close().await;
    let payload = inert_payload();
    let failure = in_invocation(PROBE_BUDGET, inert_context(), move |execution| {
        Box::pin(async move {
            worker
                .record_provider_undispatched(execution, &payload, Duration::from_secs(60))
                .await
        })
    })
    .await;
    assert_eq!(failure.code, CODE_STATE_UNAVAILABLE);
    assert_eq!(
        failure.retry_timing(),
        Some(runledger_core::jobs::JobRetryTiming::After(
            Duration::from_secs(60)
        ))
    );
    Ok(())
}

fn inert_context() -> JobContext {
    JobContext {
        job_id: Uuid::from_u128(1),
        run_number: 1,
        attempt: 1,
        worker_id: "fixture-worker".into(),
        organization_id: None,
        checkpoint: None,
    }
}

fn inert_payload() -> DeliveryJobPayload {
    DeliveryJobPayload {
        version: DELIVERY_PAYLOAD_VERSION,
        delivery_id: Uuid::from_u128(2),
        owner_id: Uuid::from_u128(3),
        record_id: Uuid::from_u128(4),
        record_generation: 1,
        payload: json!({}),
    }
}

#[tokio::test]
async fn terminal_writers_reject_terminal_sources_before_sql_acquisition() -> Result<(), BoxError> {
    let pool =
        PgPoolOptions::new().connect_lazy("postgres://fixture:fixture@127.0.0.1:9/fixture")?;
    let worker = worker(&pool)?;
    pool.close().await;
    let payload = inert_payload();
    in_invocation(PROBE_BUDGET, inert_context(), move |execution| {
        Box::pin(async move {
            for (source, expected) in [
                (ProviderEffectState::Confirmed, "invariant"),
                (ProviderEffectState::BusinessDenied, "invariant"),
                (ProviderEffectState::ManualResolution, "invariant"),
                (ProviderEffectState::Exhausted, "invariant"),
                (ProviderEffectState::AwaitingAttempt, "storage"),
                (ProviderEffectState::RetryableUndispatched, "storage"),
                (ProviderEffectState::ReconcileNeeded, "storage"),
            ] {
                let manual = worker
                    .record_manual(
                        execution,
                        &payload,
                        "guard_probe",
                        None,
                        ProviderAcceptance::RuledOut,
                        source,
                    )
                    .await;
                let denied = worker
                    .record_business_denial(execution, &payload, "guard_probe", source)
                    .await;
                for (writer, result) in [("manual", manual), ("denial", denied)] {
                    let actual = match result {
                        Err(StateError::Invariant) => "invariant",
                        Err(StateError::Storage) => "storage",
                        other => panic!("unexpected {writer} result for {source:?}: {other:?}"),
                    };
                    assert_eq!(actual, expected, "{writer} source={source:?}");
                }
            }
        })
    })
    .await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an explicitly selected disposable PostgreSQL 18 endpoint"]
async fn provider_state_lock_and_retry_boundaries() -> Result<(), Failure> {
    run_boundaries().await.map_err(Failure)
}

async fn run_boundaries() -> Result<(), BoxError> {
    if std::env::var_os("PGHOSTADDR").is_some() {
        return Err(std::io::Error::other(
            "unset PGHOSTADDR before running reference-service live tests",
        )
        .into());
    }
    let url = std::env::var("POSTGRES_TEST_ADMIN_URL")?;
    let config = postgres_test_harness::HarnessConfig::new("batter_state")?
        .with_admin_database_url(&url)
        .with_cleanup_on_start(false)
        .with_connection_budget(8)?
        .with_connections_per_database(4)?;
    let harness = postgres_test_harness::PostgresHarness::start(config).await?;
    let body = async {
        let lease = harness.empty_database().await?;
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(lease.database_url())
            .await;
        let body = match pool {
            Ok(pool) => {
                let probe_pool = pool.clone();
                let result = tokio::spawn(async move { probes(&probe_pool).await })
                    .await
                    .map_err(|error| Box::new(error) as BoxError)
                    .and_then(|result| result);
                pool.close().await;
                result
            }
            Err(error) => Err(Box::new(error) as BoxError),
        };
        finish(body, lease.cleanup().await.map_err(Into::into))?;
        Ok::<_, BoxError>(())
    }
    .await;
    let drained = harness.drain_deferred_cleanup().await;
    let shutdown = harness.shutdown().await;
    finish(
        body,
        batter::test_support::finish(drained, shutdown).map_err(Into::into),
    )?;
    Ok(())
}

async fn probes(pool: &PgPool) -> Result<(), BoxError> {
    with_profiled(pool, async |database| {
        crate::schema::initialize_schema(database).await
    })
    .await?;
    let worker = worker(pool)?;
    for effect_lock in [false, true] {
        lock_only_expiry(
            &worker,
            if effect_lock {
                LockedRow::Effect
            } else {
                LockedRow::Job
            },
        )
        .await?;
    }
    unreadable_expiry(&worker).await?;
    durable_eligibility(&worker).await?;
    stale_terminal_sources(&worker).await?;
    final_state_reserve_outlives_provider_work(&worker).await?;
    fence::interruption(&worker).await?;
    before_factory::interruption(&worker).await?;
    confirmation::ordering(&worker).await?;
    late::settlement(&worker).await?;
    invariant::finalization(&worker).await?;
    with_profiled(pool, async |database| {
        crate::delivery::service::live_tests::admitted_commit(database).await
    })
    .await?;
    Ok(())
}

async fn stale_terminal_sources(worker: &DeliveryWorker) -> Result<(), BoxError> {
    for retained in [
        ProviderEffectState::Confirmed,
        ProviderEffectState::BusinessDenied,
        ProviderEffectState::ManualResolution,
        ProviderEffectState::Exhausted,
        ProviderEffectState::RetryableUndispatched,
    ] {
        let (context, payload) = claimed(&worker.pool).await?;
        // Model another settled writer after this caller read AwaitingAttempt.
        // Preserve a provider identity and uncertainty to detect collateral loss.
        let before: Value = sqlx::query_scalar(
            "UPDATE reference_delivery_effects e SET state = $1,
                provider_effect_id = 'fixture-retained', acceptance_possible = true
              WHERE delivery_id = $2 RETURNING to_jsonb(e)",
        )
        .bind(retained.database_name())
        .bind(payload.delivery_id)
        .fetch_one(&worker.pool)
        .await?;
        let (manual, denied) = in_invocation(PROBE_BUDGET, context, {
            let (worker, payload) = (worker.clone(), payload.clone());
            move |execution| {
                Box::pin(async move {
                    let manual = worker
                        .record_manual(
                            execution,
                            &payload,
                            "stale_probe",
                            None,
                            ProviderAcceptance::RuledOut,
                            ProviderEffectState::AwaitingAttempt,
                        )
                        .await;
                    let denied = worker
                        .record_business_denial(
                            execution,
                            &payload,
                            "stale_probe",
                            ProviderEffectState::AwaitingAttempt,
                        )
                        .await;
                    (manual, denied)
                })
            }
        })
        .await;
        assert!(
            matches!(manual, Err(StateError::Invariant)),
            "{retained:?}: {manual:?}"
        );
        assert!(
            matches!(denied, Err(StateError::Invariant)),
            "{retained:?}: {denied:?}"
        );
        let after: Value = sqlx::query_scalar(
            "SELECT to_jsonb(e) FROM reference_delivery_effects e WHERE delivery_id = $1",
        )
        .bind(payload.delivery_id)
        .fetch_one(&worker.pool)
        .await?;
        assert_eq!(after, before, "stale source changed retained {retained:?}");
    }
    Ok(())
}

/// Provider work expires while its only admission slot is held. The handler
/// still commits the retained state with the final-state reserve, inside the
/// native deadline, through the production `execute` path.
async fn final_state_reserve_outlives_provider_work(
    worker: &DeliveryWorker,
) -> Result<(), BoxError> {
    let (mut context, payload) = claimed(&worker.pool).await?;
    context.organization_id = Some(payload.owner_id);
    let holder = batter::operation::OperationOwner::new(Duration::from_secs(30))?;
    let held = worker
        .admission
        .hold(holder.context(), Admission::Wait)
        .await?;
    let run =
        HandlerInvocation::for_context(FINAL_STATE_RESERVE + Duration::from_millis(100), context)?
            .execute(
                &worker.clone().into_job_handler(),
                serde_json::to_value(&payload)?,
            )
            .await;
    drop(held);
    // Returned rather than timed out: the state committed before the native deadline.
    let failure = returned_failure(run);
    assert_eq!(failure.kind, runledger_core::jobs::JobFailureKind::Timeout);
    assert_eq!(failure.code, CODE_ADMISSION_INTERRUPTED);
    let (state, outcome): (String, Option<String>) = sqlx::query_as(
        "SELECT state, outcome_code FROM reference_delivery_effects WHERE delivery_id = $1",
    )
    .bind(payload.delivery_id)
    .fetch_one(&worker.pool)
    .await?;
    assert_eq!(state, "RETRYABLE_UNDISPATCHED");
    assert_eq!(outcome.as_deref(), Some(CODE_ADMISSION_INTERRUPTED));
    Ok(())
}

fn worker(pool: &PgPool) -> Result<DeliveryWorker, BoxError> {
    Ok(DeliveryWorker::new(
        pool.clone(),
        ProviderClient::new(
            url::Url::parse("http://127.0.0.1:9/")?,
            SecretString::new("fixture-token"),
        )?,
        Bulkhead::new(BulkheadCapacity::new(1)?),
    ))
}

async fn claimed(pool: &PgPool) -> Result<(JobContext, DeliveryJobPayload), BoxError> {
    let owner = OwnerId::new(Uuid::now_v7())?;
    let record = Uuid::now_v7();
    sqlx::query("INSERT INTO reference_records (id, owner_id, generation) VALUES ($1, $2, 1)")
        .bind(record)
        .bind(owner.as_uuid())
        .execute(pool)
        .await?;
    let command = with_profiled(pool, async |database| {
        DeliveryService::new(database.clone())
            .submit(
                &batter::operation::OperationOwner::new(Duration::from_secs(5))
                    .map(|owner| owner.into_context())
                    .expect("static budget"),
                owner,
                record,
                SubmitDelivery {
                    expected_generation: 1,
                    idempotency_key: record.to_string(),
                    payload: json!({"scenario":"state-boundary"}),
                },
            )
            .await
    })
    .await?;
    let (job_id, value): (Uuid, Value) = sqlx::query_as(
        "SELECT d.job_id, c.enqueue_payload FROM reference_deliveries d
          JOIN reference_delivery_commands c ON c.delivery_id = d.id WHERE d.id = $1",
    )
    .bind(command.delivery.delivery_id)
    .fetch_one(pool)
    .await?;
    let (run_number, attempt): (i32, i32) = sqlx::query_as(
        "UPDATE job_queue SET status = 'LEASED', attempt = 1, worker_id = 'boundary-worker',
            lease_expires_at = clock_timestamp() + interval '30 seconds',
            last_heartbeat_at = clock_timestamp() WHERE id = $1 RETURNING run_number, attempt",
    )
    .bind(job_id)
    .fetch_one(pool)
    .await?;
    Ok((
        JobContext {
            job_id,
            run_number,
            attempt,
            worker_id: "boundary-worker".into(),
            organization_id: None,
            checkpoint: None,
        },
        serde_json::from_value(value)?,
    ))
}

/// Return the actual blocked backend, not a timing-only inference.
async fn wait_for_blocked_backend(pool: &PgPool, blocker: i32) -> Result<i32, BoxError> {
    Ok(tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting: Option<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity WHERE datname = current_database()
                    AND pid <> pg_backend_pid() AND $1 = ANY(pg_blocking_pids(pid))",
            )
            .bind(blocker)
            .fetch_optional(pool)
            .await?;
            if let Some(pid) = waiting {
                return Ok::<_, sqlx::Error>(pid);
            }
            tokio::task::yield_now().await;
        }
    })
    .await??)
}

async fn lock_only_expiry(worker: &DeliveryWorker, effect_lock: LockedRow) -> Result<(), BoxError> {
    let effect_lock = effect_lock == LockedRow::Effect;
    let (context, payload) = claimed(&worker.pool).await?;
    sqlx::query("UPDATE job_queue SET lease_expires_at = clock_timestamp() + interval '2 seconds' WHERE id = $1")
        .bind(context.job_id).execute(&worker.pool).await?;
    let mut blocker = worker.pool.begin().await?;
    let (query, id) = if effect_lock {
        (
            "SELECT pg_backend_pid() FROM reference_delivery_effects WHERE delivery_id = $1 FOR UPDATE",
            payload.delivery_id,
        )
    } else {
        (
            "SELECT pg_backend_pid() FROM job_queue WHERE id = $1 FOR UPDATE",
            context.job_id,
        )
    };
    // Both query alternatives above are static, controlled test SQL.
    let blocker_pid: i32 = sqlx::query_scalar(sqlx::AssertSqlSafe(query))
        .bind(id)
        .fetch_one(&mut *blocker)
        .await?;
    let mutation = in_invocation(PROBE_BUDGET, context.clone(), {
        let (worker, payload) = (worker.clone(), payload.clone());
        move |execution| {
            Box::pin(async move {
                worker
                    .record_business_denial(
                        execution,
                        &payload,
                        "fixture_denial",
                        ProviderEffectState::AwaitingAttempt,
                    )
                    .await
            })
        }
    });
    let release = async {
        wait_for_blocked_backend(&worker.pool, blocker_pid).await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            let live: bool = sqlx::query_scalar(
                "SELECT lease_expires_at > clock_timestamp() FROM job_queue WHERE id = $1",
            )
            .bind(context.job_id)
            .fetch_one(&worker.pool)
            .await?;
            assert!(live, "must witness the blocked mutation before expiry");
            loop {
                let expired: bool = sqlx::query_scalar(
                    "SELECT lease_expires_at <= clock_timestamp() FROM job_queue WHERE id = $1",
                )
                .bind(context.job_id)
                .fetch_one(&worker.pool)
                .await?;
                if expired {
                    break;
                }
                tokio::task::yield_now().await;
            }
            Ok::<_, BoxError>(())
        })
        .await??;
        blocker.commit().await?;
        Ok::<_, BoxError>(())
    };
    let (mutation, released) = tokio::join!(mutation, release);
    released?;
    assert!(
        matches!(mutation, Err(StateError::LeaseLost)),
        "expired mutation: {mutation:?}"
    );
    let state: String =
        sqlx::query_scalar("SELECT state FROM reference_delivery_effects WHERE delivery_id = $1")
            .bind(payload.delivery_id)
            .fetch_one(&worker.pool)
            .await?;
    assert_eq!(
        state, "AWAITING_ATTEMPT",
        "failed authority check must roll back effect writes"
    );
    Ok(())
}

async fn unreadable_expiry(worker: &DeliveryWorker) -> Result<(), BoxError> {
    let (context, _) = claimed(&worker.pool).await?;
    for expiry in ["infinity", "270000-01-01 UTC"] {
        sqlx::query("UPDATE job_queue SET lease_expires_at = $2::text::timestamptz WHERE id = $1")
            .bind(context.job_id)
            .bind(expiry)
            .execute(&worker.pool)
            .await?;
        let worker = worker.clone();
        let refused = in_invocation(PROBE_BUDGET, context.clone(), move |execution| {
            Box::pin(async move {
                matches!(
                    worker.begin_live_effect(execution).await,
                    Err(StateError::LeaseLost)
                )
            })
        })
        .await;
        assert!(refused, "effect transaction accepted {expiry}");
    }
    Ok(())
}

async fn durable_eligibility(worker: &DeliveryWorker) -> Result<(), BoxError> {
    let (context, payload) = claimed(&worker.pool).await?;
    let worker = worker.clone();
    in_invocation(PROBE_BUDGET, context, move |execution| {
        Box::pin(async move {
            assert!(
                worker
                    .mark_dispatch_possible(
                        execution,
                        &payload,
                        ProviderEffectState::AwaitingAttempt
                    )
                    .await
                    .unwrap()
            );
            let failure = worker
                .record_provider_undispatched(execution, &payload, Duration::from_secs(60))
                .await;
            assert_eq!(
                failure.retry_timing(),
                Some(runledger_core::jobs::JobRetryTiming::After(
                    Duration::from_secs(60)
                ))
            );
            // Drop the native completion value: nothing persists it. The effect commit
            // alone must protect both initial and proven-absence dispatch authorization.
            drop(failure);
            let loaded = worker.load(execution, &payload).await.unwrap();
            assert!(
                matches!(loaded.plan(1), EffectPlan::Defer(delay) if delay > Duration::from_secs(50))
            );
            dispatch_eligibility_boundaries(&worker, execution, &payload).await
        })
    })
    .await
}

async fn dispatch_eligibility_boundaries(
    worker: &DeliveryWorker,
    execution: JobExecution<'_>,
    payload: &DeliveryJobPayload,
) -> Result<(), BoxError> {
    let initial = worker
        .mark_dispatch_possible(
            execution,
            payload,
            ProviderEffectState::RetryableUndispatched,
        )
        .await;
    assert!(
        matches!(initial, Err(StateError::RetryDeferred(delay)) if delay > Duration::from_secs(50))
    );
    sqlx::query(
        "UPDATE reference_delivery_effects SET state = 'RECONCILE_NEEDED',
        acceptance_possible = true, dispatch_possible_at = clock_timestamp(),
        resolve_before = clock_timestamp() + interval '1 hour' WHERE delivery_id = $1",
    )
    .bind(payload.delivery_id)
    .execute(&worker.pool)
    .await?;
    let reconciled = worker
        .renew_dispatch_possible_after_absence(execution, payload)
        .await;
    assert!(
        matches!(reconciled, Err(StateError::RetryDeferred(delay)) if delay > Duration::from_secs(50))
    );
    sqlx::query("UPDATE reference_delivery_effects SET state = 'RETRYABLE_UNDISPATCHED',
        acceptance_possible = false, retry_not_before = clock_timestamp() - interval '1 second' WHERE delivery_id = $1")
        .bind(payload.delivery_id).execute(&worker.pool).await?;
    assert!(
        worker
            .mark_dispatch_possible(
                execution,
                payload,
                ProviderEffectState::RetryableUndispatched
            )
            .await
            .unwrap()
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LockedRow {
    Effect,
    Job,
}
