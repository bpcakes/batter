use uuid::Uuid;

use super::super::identifiers::{StepKey, WorkflowType};
use super::build_validation::validate_step_enqueue;
use super::errors::WorkflowBuildError;
use super::run_builder::WorkflowRunEnqueueBuilder;
use super::step_builder::WorkflowStepEnqueueBuilder;
use super::types::{
    WorkflowDependencyReleaseMode, WorkflowRunEnqueue, WorkflowStepDependencySpec,
    WorkflowStepEnqueue,
};

/// Fluent builder for workflow DAG enqueue payloads using raw string identifiers.
/// Validates graph shape on build (not job-type registration); use [`Self::step`] with
/// [`WorkflowStepEnqueueBuilder`] for per-step options.
///
/// ```rust
/// use runledger_core::jobs::WorkflowDagBuilder;
///
/// let metadata = serde_json::json!({"source": "api"});
/// let crawl_payload = serde_json::json!({"profile_id": "p_123"});
/// let classify_payload = serde_json::json!({"profile_id": "p_123"});
///
/// let run = WorkflowDagBuilder::new("profiles.research", &metadata)
///     .idempotency_key("profile:p_123:research")
///     .job("crawl", "profiles.crawl", &crawl_payload)?
///     .job("classify", "profiles.classify", &classify_payload)?
///     .after_success("classify", ["crawl"])?
///     .build()?;
///
/// assert_eq!(run.workflow_type().as_str(), "profiles.research");
/// assert_eq!(run.steps().len(), 2);
/// # Ok::<_, runledger_core::jobs::WorkflowBuildError>(())
/// ```
#[doc(alias = "dag")]
#[doc(alias = "orchestration")]
#[doc(alias = "dependencies")]
#[derive(Debug, Clone)]
pub struct WorkflowDagBuilder<'a> {
    inner: WorkflowRunEnqueueBuilder<'a>,
}

impl<'a> WorkflowDagBuilder<'a> {
    /// Creates a workflow DAG builder; blank `workflow_type` values are rejected on
    /// [`Self::build`] or [`Self::try_build`].
    #[must_use]
    pub fn new(workflow_type: &'a str, metadata: &'a serde_json::Value) -> Self {
        Self {
            inner: WorkflowRunEnqueueBuilder::new(WorkflowType::new(workflow_type), metadata),
        }
    }

    pub fn try_new(
        workflow_type: &'a str,
        metadata: &'a serde_json::Value,
    ) -> Result<Self, WorkflowBuildError> {
        Ok(Self {
            inner: WorkflowRunEnqueueBuilder::try_new(workflow_type, metadata)?,
        })
    }

    #[must_use]
    pub fn organization_id(mut self, organization_id: Uuid) -> Self {
        self.inner = self.inner.organization_id(organization_id);
        self
    }

    #[must_use]
    pub fn clear_organization_id(mut self) -> Self {
        self.inner = self.inner.clear_organization_id();
        self
    }

    #[must_use]
    pub fn idempotency_key(mut self, idempotency_key: &'a str) -> Self {
        self.inner = self.inner.idempotency_key(idempotency_key);
        self
    }

    #[must_use]
    pub fn clear_idempotency_key(mut self) -> Self {
        self.inner = self.inner.clear_idempotency_key();
        self
    }

    /// Sets a non-blank coordination key (max 512 bytes, checked on build) for
    /// `enqueue_or_get_active_workflow`, scoped across workflow types per org or globally.
    #[must_use]
    pub fn active_key(mut self, active_key: &'a str) -> Self {
        self.inner = self.inner.active_key(active_key);
        self
    }

    #[must_use]
    pub fn clear_active_key(mut self) -> Self {
        self.inner = self.inner.clear_active_key();
        self
    }

    pub fn result_step(mut self, step_key: &'a str) -> Result<Self, WorkflowBuildError> {
        self.inner = self.inner.try_result_step_key(step_key)?;
        Ok(self)
    }

    #[must_use]
    pub fn clear_result_step(mut self) -> Self {
        self.inner = self.inner.clear_result_step_key();
        self
    }

    /// Adds a job step without checking whether `job_type` is registered.
    /// Returns [`WorkflowBuildError`] on blank keys or a duplicate `step_key`.
    pub fn job(
        mut self,
        step_key: &'a str,
        job_type: &'a str,
        payload: &'a serde_json::Value,
    ) -> Result<Self, WorkflowBuildError> {
        self.check_new_step_key(step_key)?;
        let step = WorkflowStepEnqueueBuilder::try_new(step_key, job_type, payload)?.try_build()?;
        self.inner = self.inner.step(step);
        Ok(self)
    }

    /// Adds a pre-built step from [`WorkflowStepEnqueueBuilder`], preserving its settings.
    /// Returns [`WorkflowBuildError::DuplicateStepKey`] if `step`'s key already exists.
    ///
    /// ```rust
    /// use runledger_core::jobs::{WorkflowDagBuilder, WorkflowStepEnqueueBuilder};
    /// let payload = serde_json::json!({"account": "a"});
    /// let run = WorkflowDagBuilder::new("enrichment", &payload)
    ///     .active_key("enrichment:active")
    ///     .step(WorkflowStepEnqueueBuilder::try_new("account", "enrich", &payload)?
    ///         .allow_handler_continuation()
    ///         .execution_resource("provider")
    ///         .try_build()?)?
    ///     .external("approval", &payload)?
    ///     .after_success("approval", ["account"])?
    ///     .build()?;
    /// assert!(run.steps()[0].allows_handler_continuation());
    /// # Ok::<_, runledger_core::jobs::WorkflowBuildError>(())
    /// ```
    pub fn step(mut self, step: WorkflowStepEnqueue<'a>) -> Result<Self, WorkflowBuildError> {
        self.check_new_step_key(step.step_key().as_str())?;
        self.inner = self.inner.step(step);
        Ok(self)
    }

    /// Adds an external-actor step without queued-job settings (use [`Self::step`] to
    /// configure options). Errors with [`WorkflowBuildError`] on blank or duplicate keys.
    pub fn external(
        self,
        step_key: &'a str,
        payload: &'a serde_json::Value,
    ) -> Result<Self, WorkflowBuildError> {
        self.step(WorkflowStepEnqueueBuilder::try_new_external(step_key, payload)?.try_build()?)
    }

    fn check_new_step_key(&self, step_key: &str) -> Result<(), WorkflowBuildError> {
        let step_key = StepKey::try_new(step_key)
            .map_err(|_| WorkflowBuildError::BlankStepKey { step_index: None })?;
        if self
            .inner
            .steps
            .iter()
            .any(|step| step.step_key() == step_key)
        {
            return Err(WorkflowBuildError::DuplicateStepKey {
                step_key: step_key.as_str().to_owned(),
            });
        }
        Ok(())
    }

    /// Adds success-only prerequisites to an existing `step_key` (prerequisites may be added
    /// later). Errors with [`WorkflowBuildError`] on blank keys or an unknown target step.
    pub fn after_success<I>(
        self,
        step_key: &'a str,
        prerequisites: I,
    ) -> Result<Self, WorkflowBuildError>
    where
        I: IntoIterator<Item = &'a str>,
    {
        self.after(
            step_key,
            prerequisites,
            WorkflowDependencyReleaseMode::OnSuccess,
        )
    }

    /// Adds terminal-state prerequisites to an existing `step_key` (prerequisites may be
    /// added later). Errors with [`WorkflowBuildError`] on blank keys or an unknown target.
    pub fn after_terminal<I>(
        self,
        step_key: &'a str,
        prerequisites: I,
    ) -> Result<Self, WorkflowBuildError>
    where
        I: IntoIterator<Item = &'a str>,
    {
        self.after(
            step_key,
            prerequisites,
            WorkflowDependencyReleaseMode::OnTerminal,
        )
    }

    fn after<I>(
        mut self,
        step_key: &'a str,
        prerequisites: I,
        release_mode: WorkflowDependencyReleaseMode,
    ) -> Result<Self, WorkflowBuildError>
    where
        I: IntoIterator<Item = &'a str>,
    {
        let target_step_key = StepKey::try_new(step_key)
            .map_err(|_| WorkflowBuildError::BlankStepKey { step_index: None })?;
        let target_step_key_string = target_step_key.as_str().to_owned();

        let prerequisite_step_keys = prerequisites
            .into_iter()
            .map(|prerequisite_step_key| {
                StepKey::try_new(prerequisite_step_key).map_err(|_| {
                    WorkflowBuildError::BlankDependencyStepKey {
                        step_key: target_step_key_string.clone(),
                    }
                })
            })
            .collect::<Result<Vec<_>, _>>()?;

        let step = self
            .inner
            .steps
            .iter_mut()
            .find(|step| step.step_key() == target_step_key)
            .ok_or(WorkflowBuildError::UnknownStepKey {
                step_key: target_step_key_string,
            })?;

        step.dependencies.extend(
            prerequisite_step_keys
                .into_iter()
                .map(|prerequisite_step_key| WorkflowStepDependencySpec {
                    prerequisite_step_key,
                    release_mode: Some(release_mode),
                }),
        );
        Ok(self)
    }

    /// Validates the workflow shape and returns [`WorkflowRunEnqueue`] (skips job registration
    /// checks). Returns [`WorkflowBuildError`] on invalid fields, missing steps, or cycles.
    pub fn build(self) -> Result<WorkflowRunEnqueue<'a>, WorkflowBuildError> {
        self.try_build()
    }

    /// Validates the workflow shape and returns [`WorkflowRunEnqueue`] (skips job registration
    /// checks). Returns [`WorkflowBuildError`] on invalid fields, missing steps, or cycles.
    pub fn try_build(self) -> Result<WorkflowRunEnqueue<'a>, WorkflowBuildError> {
        for step in &self.inner.steps {
            validate_step_enqueue(step)?;
        }

        self.inner.try_build()
    }
}
