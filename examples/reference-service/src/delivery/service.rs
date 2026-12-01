use super::*;
#[cfg(test)]
pub(super) mod live_tests;
mod progress;

use batter::{
    admission::{Admission, Bulkhead, BulkheadError},
    operation::{OperationContext, OperationError},
};
use batter::{
    runledger::run_atomic,
    sqlx::{PgAtomicError, PgLease, PgScopeError, PgScopedSql, PgSession, SqlxFailure},
};
use runledger_postgres::jobs::{JobEnqueue, JobEnqueueDisposition, JobEnqueueOutcome};

use progress::{SettledSubmission, SubmissionProgress};

impl DeliveryService {
    /// Bind delivery commands to the application-owned native pool.
    #[must_use]
    pub fn new(database: runledger_postgres::RunledgerDatabase) -> Self {
        Self {
            pool: database.pool().clone(),
            database,
            #[cfg(test)]
            after_settlement: None,
        }
    }

    /// Submit one exact, owner-scoped delivery command under the supplied total budget.
    ///
    /// Validation precedes acquisition. Once `BEGIN` is acknowledged, the command
    /// identity, delivery and Runledger enqueue use that single transaction. No
    /// failure is retried automatically.
    pub async fn submit(
        &self,
        context: &OperationContext,
        owner: OwnerId,
        record_id: Uuid,
        request: SubmitDelivery,
    ) -> Result<SubmitResult, SubmitError> {
        match self
            .submit_with_admission(context, None, owner, record_id, request)
            .await
        {
            Ok(value) => Ok(value),
            Err(BulkheadError::Operation(OperationError::Failed(error))) => Err(error),
            Err(BulkheadError::Operation(OperationError::Interrupted(reason))) => {
                Err(SubmitError::Interrupted(reason))
            }
            Err(BulkheadError::NotAdmitted(_)) => unreachable!("no admission policy supplied"),
        }
    }

    pub(crate) async fn submit_admitted(
        &self,
        context: &OperationContext,
        bulkhead: &Bulkhead,
        owner: OwnerId,
        record_id: Uuid,
        request: SubmitDelivery,
    ) -> Result<SubmitResult, BulkheadError<SubmitError>> {
        self.submit_with_admission(context, Some(bulkhead), owner, record_id, request)
            .await
    }

    async fn submit_with_admission(
        &self,
        context: &OperationContext,
        bulkhead: Option<&Bulkhead>,
        owner: OwnerId,
        record_id: Uuid,
        request: SubmitDelivery,
    ) -> Result<SubmitResult, BulkheadError<SubmitError>> {
        let request = request.validate(record_id).map_err(|error| {
            BulkheadError::Operation(OperationError::Failed(SubmitError::Invalid(error)))
        })?;
        let progress = SubmissionProgress::new();
        let progress_in_operation = progress.clone();
        let database = self.database.clone();
        #[cfg(test)]
        let after_settlement = self.after_settlement.clone();
        let work = move |scope: OperationContext| async move {
            let result = attempt_submit(
                &database,
                &scope,
                &progress_in_operation,
                owner,
                record_id,
                &request,
            )
            .await;
            #[cfg(test)]
            if result.is_ok()
                && let Some(probe) = after_settlement
            {
                probe.interrupt().await;
            }
            result
        };
        let resolve = move |result| progress.resolve(result);
        match bulkhead {
            Some(bulkhead) => {
                bulkhead
                    .run_resolved(context, Admission::Reject, "delivery.submit", work, resolve)
                    .await
            }
            None => context
                .run_resolved("delivery.submit", work, resolve)
                .await
                .map_err(BulkheadError::Operation),
        }
    }

    /// Query a delivery by its response-generated identity within the same owner scope.
    pub async fn get_by_id(
        &self,
        context: &OperationContext,
        owner: OwnerId,
        delivery_id: Uuid,
    ) -> Result<Option<Delivery>, QueryError> {
        if delivery_id.is_nil() {
            return Err(QueryError::Invalid(ValidationError::NilDelivery));
        }
        self.query(context, move |connection| {
            Box::pin(load_delivery_by_id(connection, owner, delivery_id))
        })
        .await
    }

    /// Reconcile by the owner-retained key without needing a POST response.
    pub async fn get_by_key(
        &self,
        context: &OperationContext,
        owner: OwnerId,
        idempotency_key: &str,
    ) -> Result<Option<Delivery>, QueryError> {
        validate_idempotency_key(idempotency_key).map_err(QueryError::Invalid)?;
        let key = idempotency_key.to_owned();
        self.query(context, move |connection| {
            Box::pin(async move {
                load_command(connection, owner, &key)
                    .await?
                    .map(CommandRow::delivery)
                    .transpose()
            })
        })
        .await
    }

    async fn query<F>(
        &self,
        context: &OperationContext,
        query: F,
    ) -> Result<Option<Delivery>, QueryError>
    where
        F: for<'a, 'connection> FnOnce(
                &'a mut PgSession<'connection>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<Option<Delivery>, StorageError>>
                        + Send
                        + 'a,
                >,
            > + Send
            + 'static,
    {
        let pool = self.pool.clone();
        let result = context
            .run("delivery.query", move |scope| {
                // Erase this private phase's layout while retaining acquisition
                // and lease destruction inside the operation boundary.
                let work: std::pin::Pin<
                    Box<
                        dyn std::future::Future<
                                Output = Result<Option<Delivery>, QueryAttemptError>,
                            > + Send,
                    >,
                > = Box::pin(async move {
                    let lease = PgLease::acquire(&pool, &scope)
                        .await
                        .map_err(QueryAttemptError::Acquire)?;
                    lease
                        .with_connection(async move |connection| {
                            query(connection).await.map_err(QueryAttemptError::Storage)
                        })
                        .await
                });
                work
            })
            .await;
        match result {
            Ok(value) => Ok(value),
            Err(OperationError::Interrupted(interruption)) => {
                Err(QueryError::Interrupted(interruption))
            }
            Err(OperationError::Failed(QueryAttemptError::Acquire(
                OperationError::Interrupted(interruption),
            ))) => Err(QueryError::Interrupted(interruption)),
            Err(OperationError::Failed(QueryAttemptError::Acquire(OperationError::Failed(
                error,
            )))) => Err(QueryError::Storage(StorageError::Sqlx(error.into_native()))),
            Err(OperationError::Failed(QueryAttemptError::Storage(error))) => {
                Err(QueryError::Storage(error))
            }
        }
    }
}

#[derive(Debug)]
enum QueryAttemptError {
    Acquire(OperationError<SqlxFailure>),
    Storage(StorageError),
}

#[derive(Debug)]
struct SubmitAttemptError(Box<PgAtomicError<SubmitResult, CommandFailure>>);

impl SubmitAttemptError {
    fn into_submit_error(self) -> SubmitError {
        match *self.0 {
            PgAtomicError::Begin(error) => SubmitError::Storage(StorageError::Transaction(error)),
            PgAtomicError::Rejected(CommandFailure::Rejected(error)) => {
                SubmitError::Rejected(error)
            }
            PgAtomicError::Rejected(CommandFailure::Storage(error)) => SubmitError::Storage(error),
            PgAtomicError::CommitNotSubmitted(evidence) => {
                SubmitError::NotCommitted(Box::new(evidence))
            }
            PgAtomicError::Uncertain(error) => {
                SubmitError::Uncertain(UncertainSubmission::Atomic(Box::new(error)))
            }
        }
    }
}

async fn attempt_submit(
    database: &runledger_postgres::RunledgerDatabase,
    _context: &OperationContext,
    progress: &SubmissionProgress,
    owner: OwnerId,
    record_id: Uuid,
    request: &ValidatedSubmit,
) -> Result<SettledSubmission, SubmitAttemptError> {
    // The callback is invoked only after BEGIN. Retain that distinction for an
    // interrupted OperationContext without exporting any provisional body output.
    let mut active = None;
    let result = run_atomic(database, async |scope| {
        active = Some(progress.transaction_began());
        let mut queue = scope.queue();
        let prepared = queue
            .application(async |sql| prepare_submission(sql, owner, record_id, request).await)
            .await
            .map_err(command_scope_failure)?;
        let (new, generation) = match prepared {
            PreparedSubmission::Replayed(result) => return Ok(result),
            PreparedSubmission::New(new, generation) => (new, generation),
        };
        let enqueue = JobEnqueue {
            job_type: JobType::new(DELIVERY_JOB_TYPE),
            organization_id: Some(owner.as_uuid()),
            payload: &new.enqueue_payload,
            priority: Some(ENQUEUE_PRIORITY),
            max_attempts: Some(ENQUEUE_MAX_ATTEMPTS),
            timeout_seconds: Some(ENQUEUE_TIMEOUT_SECONDS),
            next_run_at: None,
            idempotency_key: Some(&new.enqueue_idempotency_key),
            stage: Some(JobStage::Queued),
        };
        let outcome = queue
            .enqueue_job(&enqueue)
            .await
            .map_err(|error| match error {
                PgScopeError::Application(error) => {
                    CommandFailure::Storage(StorageError::Runledger(error))
                }
                PgScopeError::Terminal(error) => {
                    CommandFailure::Storage(StorageError::Enqueue(Box::new(error)))
                }
            })?;
        queue
            .application(async |sql| {
                if outcome.disposition != JobEnqueueDisposition::Inserted {
                    return Err(StorageError::Invariant(
                        "new command resolved to an existing upstream job",
                    )
                    .into());
                }
                insert_delivery(
                    sql,
                    owner,
                    request,
                    new.delivery_id,
                    &outcome,
                    &new.provider_key,
                    &new.provider_payload,
                )
                .await?;
                Ok(SubmitResult {
                    disposition: SubmitDisposition::Accepted,
                    delivery: Delivery {
                        delivery_id: new.delivery_id,
                        record_id,
                        generation,
                        payload: request.payload.clone(),
                        state: DeliveryState::from_job_status(outcome.status),
                        provider: ProviderOutcome {
                            state: ProviderEffectState::AwaitingAttempt,
                            provider_effect_id: None,
                            acceptance_possible: false,
                        },
                    },
                })
            })
            .await
            .map_err(command_scope_failure)
    })
    .await;
    // No await between runner acknowledgement and retained completion.
    match result {
        Ok(result) => Ok(active.expect("runner invoked body").committed(result)),
        Err(PgAtomicError::Rejected(error)) => {
            Ok(active.expect("runner invoked body").rolled_back(error))
        }
        Err(error) => Err(SubmitAttemptError(Box::new(error))),
    }
}

fn command_scope_failure(error: PgScopeError<CommandFailure>) -> CommandFailure {
    match error {
        PgScopeError::Application(error) => error,
        PgScopeError::Terminal(error) => {
            CommandFailure::Storage(StorageError::Scope(Box::new(error)))
        }
    }
}

enum PreparedSubmission {
    Replayed(SubmitResult),
    New(Box<NewDelivery>, i64),
}

struct NewDelivery {
    delivery_id: Uuid,
    enqueue_idempotency_key: String,
    enqueue_payload: Value,
    provider_key: String,
    provider_payload: ProviderEffectRequest,
}

fn prepare_new_delivery(
    owner: OwnerId,
    record_id: Uuid,
    request: &ValidatedSubmit,
) -> Result<NewDelivery, StorageError> {
    let delivery_id = Uuid::now_v7();
    let enqueue_idempotency_key = format!("delivery:{delivery_id}");
    let delivery_payload = DeliveryJobPayload {
        version: DELIVERY_PAYLOAD_VERSION,
        delivery_id,
        owner_id: owner.as_uuid(),
        record_id,
        record_generation: request.expected_generation,
        payload: request.payload.clone(),
    };
    let enqueue_payload = serde_json::to_value(&delivery_payload)
        .map_err(|_| StorageError::Invariant("delivery payload encoding failed"))?;
    let provider_payload = provider_request(&delivery_payload);
    let provider_key = provider_payload.idempotency_key();
    Ok(NewDelivery {
        delivery_id,
        enqueue_idempotency_key,
        enqueue_payload,
        provider_key,
        provider_payload,
    })
}

async fn prepare_submission(
    transaction: &mut PgScopedSql<'_>,
    owner: OwnerId,
    record_id: Uuid,
    request: &ValidatedSubmit,
) -> Result<PreparedSubmission, CommandFailure> {
    let new = prepare_new_delivery(owner, record_id, request)?;
    let inserted = insert_command_identity(
        transaction,
        owner,
        record_id,
        request,
        new.delivery_id,
        &new.enqueue_idempotency_key,
        &new.enqueue_payload,
    )
    .await?;

    if !inserted {
        let retained = load_command(transaction, owner, &request.idempotency_key)
            .await?
            .ok_or(StorageError::Invariant(
                "conflicting command identity disappeared",
            ))?;
        if retained.record_id != record_id
            || retained.expected_generation != request.expected_generation
            || retained.request_payload != request.payload
        {
            return Err(SubmitRejection::IdempotencyConflict.into());
        }
        return Ok(PreparedSubmission::Replayed(SubmitResult {
            disposition: SubmitDisposition::Replayed,
            delivery: retained.delivery()?,
        }));
    }

    let generation: Option<i64> = sqlx::query_scalar(
        "SELECT generation
           FROM reference_records
          WHERE id = $1 AND owner_id = $2
          FOR UPDATE",
    )
    .bind(record_id)
    .bind(owner.as_uuid())
    .fetch_optional(transaction.executor())
    .await
    .map_err(StorageError::from)?;
    let Some(generation) = generation else {
        return Err(SubmitRejection::RecordNotObserved.into());
    };
    if generation != request.expected_generation {
        return Err(SubmitRejection::StaleGeneration {
            current_generation: generation,
        }
        .into());
    }

    Ok(PreparedSubmission::New(Box::new(new), generation))
}

async fn insert_command_identity(
    transaction: &mut PgScopedSql<'_>,
    owner: OwnerId,
    record_id: Uuid,
    request: &ValidatedSubmit,
    delivery_id: Uuid,
    enqueue_idempotency_key: &str,
    enqueue_payload: &Value,
) -> Result<bool, StorageError> {
    let inserted: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO reference_delivery_commands (
            owner_id, idempotency_key, delivery_id, record_id, expected_generation,
            request_payload, enqueue_job_type, enqueue_idempotency_key, enqueue_payload,
            enqueue_priority, enqueue_max_attempts, enqueue_timeout_seconds, enqueue_stage
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
         ON CONFLICT (owner_id, idempotency_key) DO NOTHING
         RETURNING delivery_id",
    )
    .bind(owner.as_uuid())
    .bind(&request.idempotency_key)
    .bind(delivery_id)
    .bind(record_id)
    .bind(request.expected_generation)
    .bind(&request.payload)
    .bind(DELIVERY_JOB_TYPE)
    .bind(enqueue_idempotency_key)
    .bind(enqueue_payload)
    .bind(ENQUEUE_PRIORITY)
    .bind(ENQUEUE_MAX_ATTEMPTS)
    .bind(ENQUEUE_TIMEOUT_SECONDS)
    .bind(JobStage::Queued.as_db_value())
    .fetch_optional(transaction.executor())
    .await
    .map_err(StorageError::from)?;
    Ok(inserted.is_some())
}

async fn insert_delivery(
    transaction: &mut PgScopedSql<'_>,
    owner: OwnerId,
    request: &ValidatedSubmit,
    delivery_id: Uuid,
    outcome: &JobEnqueueOutcome,
    provider_key: &str,
    provider_payload: &ProviderEffectRequest,
) -> Result<(), StorageError> {
    let result = sqlx::query(
        "INSERT INTO reference_deliveries (id, owner_id, idempotency_key, job_id)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(delivery_id)
    .bind(owner.as_uuid())
    .bind(&request.idempotency_key)
    .bind(outcome.job_id)
    .execute(transaction.executor())
    .await?;
    if result.rows_affected() != 1 {
        return Err(StorageError::Invariant("delivery insert changed no row"));
    }
    let effect = sqlx::query(
        "INSERT INTO reference_delivery_effects (
            delivery_id, owner_id, record_id, record_generation,
            provider_key, provider_payload
         ) VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(delivery_id)
    .bind(owner.as_uuid())
    .bind(provider_payload.record_id)
    .bind(provider_payload.record_generation)
    .bind(provider_key)
    .bind(
        serde_json::to_value(provider_payload)
            .map_err(|_| StorageError::Invariant("provider payload encoding failed"))?,
    )
    .execute(transaction.executor())
    .await?;
    if effect.rows_affected() != 1 {
        return Err(StorageError::Invariant(
            "delivery effect insert changed no row",
        ));
    }
    Ok(())
}
