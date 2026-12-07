use std::borrow::Cow;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize, Serializer};
use uuid::Uuid;

use super::JobFailureKind;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobCompletionDisposition {
    #[default]
    Succeed,
    ContinueAfter(Duration),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum JobProgressValidationError {
    NegativeDone { actual: i64 },
    NegativeTotal { actual: i64 },
    DoneExceedsTotal { done: i64, total: i64 },
}

impl std::fmt::Display for JobProgressValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NegativeDone { actual } => {
                write!(f, "progress_done must be non-negative, got {actual}")
            }
            Self::NegativeTotal { actual } => {
                write!(f, "progress_total must be non-negative, got {actual}")
            }
            Self::DoneExceedsTotal { done, total } => write!(
                f,
                "progress_done must not exceed progress_total, got progress_done={done}, progress_total={total}"
            ),
        }
    }
}

impl std::error::Error for JobProgressValidationError {}

/// Validates that supplied progress counts are non-negative and `done <= total`.
/// Merge partial updates with the locked durable row before calling.
pub const fn validate_job_progress(
    progress_done: Option<i64>,
    progress_total: Option<i64>,
) -> Result<(), JobProgressValidationError> {
    if let Some(actual) = progress_done
        && actual < 0
    {
        return Err(JobProgressValidationError::NegativeDone { actual });
    }
    if let Some(actual) = progress_total
        && actual < 0
    {
        return Err(JobProgressValidationError::NegativeTotal { actual });
    }
    if let (Some(done), Some(total)) = (progress_done, progress_total)
        && done > total
    {
        return Err(JobProgressValidationError::DoneExceedsTotal { done, total });
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct JobProgress {
    done: i64,
    total: i64,
}

impl JobProgress {
    const fn new(done: i64, total: i64) -> Result<Self, JobProgressValidationError> {
        match validate_job_progress(Some(done), Some(total)) {
            Ok(()) => {}
            Err(error) => return Err(error),
        }
        Ok(Self { done, total })
    }

    #[must_use]
    const fn done(self) -> i64 {
        self.done
    }

    #[must_use]
    const fn total(self) -> i64 {
        self.total
    }
}

/// A handler's in-process completion result.
/// Continuations cannot carry output and require persisted opt-in for workflow job steps.
/// Progress counts must be both absent/null or both non-negative with `done <= total`.
///
/// ```
/// use runledger_core::jobs::{JobCompletion, JobCompletionDisposition};
/// use serde_json::{Value, json};
///
/// let stored = r#"{
///     "progress_done": 4,
///     "progress_total": null,
///     "checkpoint": {"cursor": 4},
///     "output": {"result": "ok"}
/// }"#;
/// let mut repaired: Value = serde_json::from_str(stored)?;
/// repaired["progress_total"] = json!(10); // From authoritative application state.
/// let completion: JobCompletion = serde_json::from_value(repaired.clone())?;
/// assert_eq!(completion.progress_done(), Some(4));
/// assert_eq!(completion.progress_total(), Some(10));
/// assert_eq!(completion.checkpoint_value(), Some(&json!({"cursor": 4})));
/// assert_eq!(completion.output(), Some(&json!({"result": "ok"})));
/// // Legacy payloads without a disposition still default to terminal success.
/// assert_eq!(completion.disposition(), JobCompletionDisposition::Succeed);
///
/// // Persist this validated JSON through the application's storage mechanism.
/// // Serializing the Value preserves any fields outside JobCompletion's schema.
/// let repaired_json = serde_json::to_string(&repaired)?;
/// # Ok::<(), serde_json::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobCompletion {
    disposition: JobCompletionDisposition,
    progress: Option<JobProgress>,
    checkpoint: Option<serde_json::Value>,
    output: Option<serde_json::Value>,
}

#[derive(Serialize)]
struct SerializableJobCompletion<'a> {
    disposition: JobCompletionDisposition,
    progress_done: Option<i64>,
    progress_total: Option<i64>,
    checkpoint: Option<&'a serde_json::Value>,
    output: Option<&'a serde_json::Value>,
}

#[derive(Deserialize)]
struct SerializedJobCompletion {
    #[serde(default)]
    disposition: JobCompletionDisposition,
    progress_done: Option<i64>,
    progress_total: Option<i64>,
    checkpoint: Option<serde_json::Value>,
    output: Option<serde_json::Value>,
}

impl<'de> Deserialize<'de> for JobCompletion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let serialized = SerializedJobCompletion::deserialize(deserializer)?;
        if matches!(
            serialized.disposition,
            JobCompletionDisposition::ContinueAfter(_)
        ) && serialized.output.is_some()
        {
            return Err(serde::de::Error::custom(
                "continuation completion cannot carry final output",
            ));
        }

        let progress = match (serialized.progress_done, serialized.progress_total) {
            (None, None) => None,
            (Some(done), Some(total)) => {
                Some(JobProgress::new(done, total).map_err(serde::de::Error::custom)?)
            }
            _ => {
                return Err(serde::de::Error::custom(
                    "completion progress must provide both progress_done and progress_total",
                ));
            }
        };

        Ok(Self {
            disposition: serialized.disposition,
            progress,
            checkpoint: serialized.checkpoint,
            output: serialized.output,
        })
    }
}

impl Serialize for JobCompletion {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        SerializableJobCompletion {
            disposition: self.disposition,
            progress_done: self.progress_done(),
            progress_total: self.progress_total(),
            checkpoint: self.checkpoint.as_ref(),
            output: self.output.as_ref(),
        }
        .serialize(serializer)
    }
}

impl JobCompletion {
    #[must_use]
    pub fn success() -> Self {
        Self {
            disposition: JobCompletionDisposition::Succeed,
            progress: None,
            checkpoint: None,
            output: None,
        }
    }

    /// Completes this bounded slice and makes the logical job immediately eligible to run again.
    /// Workflow job steps require a persisted handler-continuation opt-in.
    #[must_use]
    pub fn continue_now() -> Self {
        Self::continue_after(Duration::ZERO)
    }

    /// Completes this bounded slice and schedules another run after `delay`.
    /// Delays round up to 1 microsecond; unrepresentable delays or timestamps dead-letter with
    /// `job.invalid_continuation_delay`. Workflow job steps require continuation opt-in.
    #[must_use]
    pub fn continue_after(delay: Duration) -> Self {
        Self {
            disposition: JobCompletionDisposition::ContinueAfter(delay),
            progress: None,
            checkpoint: None,
            output: None,
        }
    }

    #[must_use]
    pub fn with_output(output: serde_json::Value) -> Self {
        Self {
            output: Some(output),
            ..Self::success()
        }
    }

    #[must_use]
    pub const fn disposition(&self) -> JobCompletionDisposition {
        self.disposition
    }

    #[must_use]
    pub const fn output(&self) -> Option<&serde_json::Value> {
        self.output.as_ref()
    }

    pub fn progress(
        mut self,
        progress_done: i64,
        progress_total: i64,
    ) -> Result<Self, JobProgressValidationError> {
        self.progress = Some(JobProgress::new(progress_done, progress_total)?);
        Ok(self)
    }

    #[must_use]
    pub const fn progress_done(&self) -> Option<i64> {
        match self.progress {
            Some(progress) => Some(progress.done()),
            None => None,
        }
    }

    #[must_use]
    pub const fn progress_total(&self) -> Option<i64> {
        match self.progress {
            Some(progress) => Some(progress.total()),
            None => None,
        }
    }

    #[must_use]
    pub const fn checkpoint_value(&self) -> Option<&serde_json::Value> {
        self.checkpoint.as_ref()
    }

    #[must_use]
    pub fn checkpoint(mut self, checkpoint: serde_json::Value) -> Self {
        self.checkpoint = Some(checkpoint);
        self
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{TimeZone, Utc};
    use serde_json::json;

    use super::{JobCompletion, JobCompletionDisposition, JobContext, JobFailure, JobRetryTiming};

    #[test]
    fn continuation_constructors_preserve_progress_and_checkpoint_builders() {
        let immediate = JobCompletion::continue_now()
            .progress(4, 10)
            .expect("valid progress")
            .checkpoint(json!({"cursor": 4}));
        assert_eq!(
            immediate.disposition(),
            JobCompletionDisposition::ContinueAfter(Duration::ZERO)
        );
        assert_eq!(immediate.progress_done(), Some(4));
        assert_eq!(immediate.progress_total(), Some(10));
        assert_eq!(immediate.checkpoint_value(), Some(&json!({"cursor": 4})));
        assert_eq!(immediate.output(), None);

        let delayed = JobCompletion::continue_after(Duration::from_secs(30));
        assert_eq!(
            delayed.disposition(),
            JobCompletionDisposition::ContinueAfter(Duration::from_secs(30))
        );
    }

    #[test]
    fn terminal_success_uses_succeed_disposition() {
        assert_eq!(
            JobCompletion::success().disposition(),
            JobCompletionDisposition::Succeed
        );
        assert_eq!(
            JobCompletion::with_output(json!({"result": "ok"})).disposition(),
            JobCompletionDisposition::Succeed
        );
    }

    #[test]
    fn legacy_serialized_completion_defaults_to_succeed() {
        let completion: JobCompletion = serde_json::from_value(json!({
            "progress_done": 4,
            "progress_total": 10,
            "checkpoint": {"cursor": 4},
            "output": null
        }))
        .expect("pre-0.6 completion should remain deserializable");

        assert_eq!(completion.disposition(), JobCompletionDisposition::Succeed);
        assert_eq!(completion.progress_done(), Some(4));
        assert_eq!(completion.progress_total(), Some(10));
        assert_eq!(completion.checkpoint_value(), Some(&json!({"cursor": 4})));
        assert_eq!(completion.output(), None);
    }

    #[test]
    fn completion_serialization_preserves_the_public_field_shape() {
        let completion = JobCompletion::continue_now()
            .progress(4, 10)
            .expect("valid progress")
            .checkpoint(json!({"cursor": 4}));

        assert_eq!(
            serde_json::to_value(completion).expect("serialize completion"),
            json!({
                "disposition": {"continue_after": {"secs": 0, "nanos": 0}},
                "progress_done": 4,
                "progress_total": 10,
                "checkpoint": {"cursor": 4},
                "output": null
            })
        );
    }

    #[test]
    fn completion_progress_rejects_invalid_values_at_construction() {
        assert_eq!(
            JobCompletion::success().progress(-1, 10),
            Err(super::JobProgressValidationError::NegativeDone { actual: -1 })
        );
        assert_eq!(
            JobCompletion::success().progress(0, -1),
            Err(super::JobProgressValidationError::NegativeTotal { actual: -1 })
        );
        assert_eq!(
            JobCompletion::success().progress(11, 10),
            Err(super::JobProgressValidationError::DoneExceedsTotal {
                done: 11,
                total: 10,
            })
        );
    }

    #[test]
    fn serialized_invalid_completion_progress_is_rejected() {
        let error = serde_json::from_value::<JobCompletion>(json!({
            "progress_done": 2,
            "progress_total": 1,
            "checkpoint": null,
            "output": null
        }))
        .expect_err("invalid serialized progress must be rejected at the type boundary");

        assert!(error.to_string().contains("progress_done must not exceed"));
    }

    #[test]
    fn serialized_partial_completion_progress_is_rejected() {
        let error = serde_json::from_value::<JobCompletion>(json!({
            "progress_done": 2,
            "progress_total": null,
            "checkpoint": null,
            "output": null
        }))
        .expect_err("partial serialized progress must be rejected at the type boundary");

        assert!(error.to_string().contains("must provide both"));
    }

    #[test]
    fn serialized_continuation_with_output_is_rejected() {
        let error = serde_json::from_value::<JobCompletion>(json!({
            "disposition": {"continue_after": {"secs": 0, "nanos": 0}},
            "progress_done": null,
            "progress_total": null,
            "checkpoint": null,
            "output": {"must_not_be_dropped": true}
        }))
        .expect_err("continuation output must be rejected at the type boundary");

        assert!(
            error
                .to_string()
                .contains("continuation completion cannot carry final output")
        );
    }

    #[test]
    fn legacy_serialized_job_context_defaults_to_no_checkpoint() {
        let context: JobContext = serde_json::from_value(json!({
            "job_id": "00000000-0000-0000-0000-000000000001",
            "run_number": 1,
            "attempt": 1,
            "organization_id": null,
            "worker_id": "legacy-worker"
        }))
        .expect("pre-checkpoint job context should remain deserializable");

        assert_eq!(context.checkpoint, None);
    }

    #[test]
    fn retry_timing_builders_use_the_last_selection() {
        let retry_at = Utc
            .with_ymd_and_hms(2026, 7, 28, 12, 30, 0)
            .single()
            .expect("valid reset timestamp");
        let absolute = JobFailure::retryable("provider.rate_limited", "retry at reset")
            .retry_not_before_delay(Duration::from_secs(30))
            .retry_not_before(retry_at);
        assert_eq!(absolute.retry_timing(), Some(JobRetryTiming::At(retry_at)));

        let relative = JobFailure::retryable("provider.rate_limited", "retry later")
            .retry_not_before(retry_at)
            .retry_not_before_delay(Duration::from_secs(45));
        assert_eq!(
            relative.retry_timing(),
            Some(JobRetryTiming::After(Duration::from_secs(45)))
        );
    }

    #[test]
    fn ordinary_failure_serialization_keeps_the_legacy_shape() {
        let serialized = serde_json::to_value(JobFailure::retryable(
            "job.test.retryable",
            "retryable failure",
        ))
        .expect("serialize retryable failure");

        assert_eq!(
            serialized,
            json!({
                "kind": "RETRYABLE",
                "code": "job.test.retryable",
                "message": "retryable failure"
            })
        );
    }

    #[test]
    fn relative_retry_timing_serializes_exactly() {
        let serialized = serde_json::to_value(
            JobFailure::retryable("provider.rate_limited", "retry later")
                .retry_not_before_delay(Duration::from_millis(250)),
        )
        .expect("serialize timed retryable failure");

        assert_eq!(
            serialized,
            json!({
                "kind": "RETRYABLE",
                "code": "provider.rate_limited",
                "message": "retry later",
                "retry_timing": {
                    "after": {
                        "secs": 0,
                        "nanos": 250_000_000
                    }
                }
            })
        );
    }

    #[test]
    fn absolute_retry_timing_serializes_exactly() {
        let retry_at = Utc
            .with_ymd_and_hms(2026, 7, 28, 12, 30, 0)
            .single()
            .expect("valid reset timestamp");
        let serialized = serde_json::to_value(
            JobFailure::retryable("provider.rate_limited", "retry at reset")
                .retry_not_before(retry_at),
        )
        .expect("serialize absolute retry timing");

        assert_eq!(
            serialized,
            json!({
                "kind": "RETRYABLE",
                "code": "provider.rate_limited",
                "message": "retry at reset",
                "retry_timing": {
                    "at": "2026-07-28T12:30:00Z"
                }
            })
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum JobRetryTiming {
    /// Do not schedule another attempt before this duration has elapsed from
    /// the persistence database's completion clock.
    After(Duration),
    At(DateTime<Utc>),
}

/// A handler failure with an optional retry lower bound, constructed via [`Self::new`].
/// Messages are persisted verbatim and never redacted—do not include credentials or raw
/// error `Display`/`Debug` output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JobFailure {
    pub kind: JobFailureKind,
    pub code: &'static str,
    /// Persisted verbatim; see the [message policy](Self).
    pub message: Cow<'static, str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_timing: Option<JobRetryTiming>,
}

impl JobFailure {
    /// Constructs a failure whose `message` is persisted verbatim.
    /// Never include credentials or raw error `Display`/`Debug` output.
    #[must_use]
    pub fn new(
        kind: JobFailureKind,
        code: &'static str,
        message: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self {
            kind,
            code,
            message: message.into(),
            retry_timing: None,
        }
    }

    #[must_use]
    pub fn retryable(code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(JobFailureKind::Retryable, code, message)
    }

    #[must_use]
    pub fn terminal(code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(JobFailureKind::Terminal, code, message)
    }

    #[must_use]
    pub fn timeout(code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(JobFailureKind::Timeout, code, message)
    }

    #[must_use]
    pub fn lease_expired(code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(JobFailureKind::LeaseExpired, code, message)
    }

    #[must_use]
    pub fn panicked(code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(JobFailureKind::Panicked, code, message)
    }

    #[deprecated(
        since = "0.8.0",
        note = "use retry_not_before_delay; relative retry timing is a lower bound, not an exact override"
    )]
    #[must_use]
    pub fn retry_after(mut self, delay: Duration) -> Self {
        self.retry_timing = Some(JobRetryTiming::After(delay));
        self
    }

    /// Sets a lower bound of `delay` before retrying (still consumes attempt budget).
    /// Positive sub-millisecond delays round up to 1 ms; effective retry time is `max(policy,
    /// delay)`. Unrepresentable delays become terminal `job.invalid_retry_timing` failures.
    #[must_use]
    pub fn retry_not_before_delay(mut self, delay: Duration) -> Self {
        self.retry_timing = Some(JobRetryTiming::After(delay));
        self
    }

    #[deprecated(
        since = "0.8.0",
        note = "use retry_not_before; absolute retry timing is a lower bound, not an exact override"
    )]
    #[must_use]
    pub fn retry_at(mut self, retry_at: DateTime<Utc>) -> Self {
        self.retry_timing = Some(JobRetryTiming::At(retry_at));
        self
    }

    /// Sets a lower-bound timestamp before retrying (still consumes attempt budget).
    /// The effective retry time is the later of policy backoff and `retry_not_before`.
    #[must_use]
    pub fn retry_not_before(mut self, retry_not_before: DateTime<Utc>) -> Self {
        self.retry_timing = Some(JobRetryTiming::At(retry_not_before));
        self
    }

    #[must_use]
    pub const fn retry_timing(&self) -> Option<JobRetryTiming> {
        self.retry_timing
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobContext {
    pub job_id: Uuid,
    pub run_number: i32,
    pub attempt: i32,
    pub organization_id: Option<Uuid>,
    /// Lease owner recorded on `job_queue` and `job_attempts` for this attempt.
    /// Used by native execution and dead-letter hooks (`JobDeadLetterOrigin` gives hook source).
    pub worker_id: String,
    /// Durable resume checkpoint for this run (prior checkpoint for handlers, or latest
    /// committed checkpoint for dead-letter hooks).
    #[serde(default)]
    pub checkpoint: Option<serde_json::Value>,
}
