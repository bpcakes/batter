//! Runledger job gates capture once before typed decoding and give that view to the handler. A
//! later switch change cannot interrupt an invocation. [`GatePolicy`] distinguishes a trip from
//! missing publication.
//!
//! ```
//! use batter_flags::{Flags, core::KillSwitch, jobs::{
//!     FlagAwareHandler, JobFlags, GatePolicy, DirectWhenTripped, Recheck,
//! }};
//! use runledger_core::{prelude::async_trait, jobs::{
//!     JobType, JobExecution, JobCompletion, JobFailure,
//! }};
//! use serde_json::Value;
//! use std::time::Duration;
//! struct Export;
//! #[async_trait]
//! impl FlagAwareHandler for Export {
//!     fn job_type(&self) -> JobType<'static> { JobType::new("example.export") }
//!     async fn execute(&self, _: JobExecution<'_>, _: &JobFlags, _: Value)
//!         -> Result<JobCompletion, JobFailure> { Ok(JobCompletion::success()) }
//! }
//! fn register(flags: &Flags, halt: &KillSwitch) -> Result<(), Box<dyn std::error::Error>> {
//!     let recheck = Recheck::after(Duration::from_secs(30))?;
//!     let handler = flags.gated_direct(Export, halt, GatePolicy {
//!         when_tripped: DirectWhenTripped::Defer(recheck), awaiting: recheck,
//!     })?;
//!     # let _ = handler;
//!     Ok(())
//! }
//! ```

mod handler;
mod policy;
mod view;

pub use handler::{FlagAwareHandler, FlagAwareTypedHandler, TypedFlagAware};
pub use policy::{DirectWhenTripped, GatePolicy, Recheck, RecheckError, StepWhenTripped};
pub use view::{JobFlags, UnpinnedBecause};

use crate::{Flags, GateError, flags::gate::SwitchGate, reader::WorkCapture};
use batter_flags_core::{KillSwitch, low_level::GateReading};
use runledger_core::{
    jobs::{
        JobCompletion, JobContext, JobDeadLetterInfo, JobExecution, JobFailure, JobHandler, JobType,
    },
    prelude::async_trait,
};
use serde_json::Value;

/// View-only wrapper, constructed solely by [`Flags::flagged`].
pub struct FlaggedHandler<H> {
    flags: Flags,
    inner: H,
    awaiting: Recheck,
}

/// Checked switch and view wrapper, constructed solely by the two gate methods
/// on [`Flags`]. Its native dead-letter callback forwards raw JSON unchanged.
pub struct GatedHandler<H> {
    gate: SwitchGate,
    inner: H,
    scope: Scope,
    awaiting: Recheck,
}

#[derive(Clone, Copy)]
enum Scope {
    Direct(DirectWhenTripped),
    Step(StepWhenTripped),
}

impl Flags {
    /// Captures one view per invocation without gating the job type. Under
    /// `unready_until_loaded`, defers until first publication using `awaiting`. Serving
    /// defaults allows immediate execution.
    pub fn flagged<H: FlagAwareHandler>(&self, inner: H, awaiting: Recheck) -> FlaggedHandler<H> {
        FlaggedHandler {
            flags: self.clone(),
            inner,
            awaiting,
        }
    }

    /// Gate an application-declared direct job type. Validates switch catalog
    /// and process ownership before registration; see the module example.
    pub fn gated_direct<H: FlagAwareHandler>(
        &self,
        inner: H,
        switch: &KillSwitch,
        policy: GatePolicy<DirectWhenTripped>,
    ) -> Result<GatedHandler<H>, GateError> {
        Ok(GatedHandler {
            gate: self.gate(switch)?,
            inner,
            scope: Scope::Direct(policy.when_tripped),
            awaiting: policy.awaiting,
        })
    }

    /// Gate a workflow-capable type; the policy cannot express continuation.
    ///
    /// ```compile_fail
    /// # use batter_flags::{Flags, core::KillSwitch, jobs::*};
    /// # fn invalid<H: FlagAwareHandler>(flags: &Flags, inner: H, switch: &KillSwitch, recheck: Recheck) {
    /// flags.gated_workflow_step(inner, switch, GatePolicy {
    ///     when_tripped: DirectWhenTripped::Defer(recheck), awaiting: recheck,
    /// });
    /// # }
    /// ```
    pub fn gated_workflow_step<H: FlagAwareHandler>(
        &self,
        inner: H,
        switch: &KillSwitch,
        policy: GatePolicy<StepWhenTripped>,
    ) -> Result<GatedHandler<H>, GateError> {
        Ok(GatedHandler {
            gate: self.gate(switch)?,
            inner,
            scope: Scope::Step(policy.when_tripped),
            awaiting: policy.awaiting,
        })
    }
}

fn services_required() -> JobFailure {
    JobFailure::terminal(
        "job.execution_services_required",
        "This handler requires runtime-owned execution services.",
    )
}

fn dropped() -> JobFailure {
    JobFailure::terminal(
        "flags.job_type_dropped",
        "Job type was dropped by its flag gate.",
    )
}

fn deferred(recheck: Recheck, context: &JobContext) -> JobFailure {
    JobFailure::retryable(
        "flags.job_type_deferred",
        "Job type is deferred by its flag gate.",
    )
    .retry_not_before_delay(recheck.delay(context))
}

#[async_trait]
impl<H: FlagAwareHandler> JobHandler for FlaggedHandler<H> {
    fn job_type(&self) -> JobType<'static> {
        self.inner.job_type()
    }
    async fn execute(&self, _: JobContext, _: Value) -> Result<JobCompletion, JobFailure> {
        Err(services_required())
    }
    async fn execute_with_services(
        &self,
        execution: JobExecution<'_>,
        payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        match self.flags.capture_for_work() {
            WorkCapture::Serve(view) => {
                self.inner
                    .execute(execution, &JobFlags(view), payload)
                    .await
            }
            WorkCapture::Unready => Err(deferred(self.awaiting, execution.context())),
        }
    }
    async fn on_dead_letter(&self, context: JobContext, payload: Value, info: JobDeadLetterInfo) {
        self.inner.on_dead_letter(context, payload, info).await;
    }
}

#[async_trait]
impl<H: FlagAwareHandler> JobHandler for GatedHandler<H> {
    fn job_type(&self) -> JobType<'static> {
        self.inner.job_type()
    }
    async fn execute(&self, _: JobContext, _: Value) -> Result<JobCompletion, JobFailure> {
        Err(services_required())
    }
    async fn execute_with_services(
        &self,
        execution: JobExecution<'_>,
        payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        let entered = self.gate.enter();
        match entered.reading {
            GateReading::Open(_) => {
                self.inner
                    .execute(execution, &JobFlags(entered.view), payload)
                    .await
            }
            GateReading::AwaitingPublication(_) => match self.scope {
                Scope::Direct(_) => Ok(JobCompletion::continue_after(
                    self.awaiting.delay(execution.context()),
                )),
                Scope::Step(_) => Err(deferred(self.awaiting, execution.context())),
            },
            GateReading::Tripped(_) => match self.scope {
                Scope::Direct(DirectWhenTripped::Defer(recheck)) => Ok(
                    JobCompletion::continue_after(recheck.delay(execution.context())),
                ),
                Scope::Direct(DirectWhenTripped::DeferAttempt(recheck))
                | Scope::Step(StepWhenTripped::DeferAttempt(recheck)) => {
                    Err(deferred(recheck, execution.context()))
                }
                Scope::Direct(DirectWhenTripped::Drop) | Scope::Step(StepWhenTripped::Drop) => {
                    Err(dropped())
                }
            },
        }
    }
    async fn on_dead_letter(&self, context: JobContext, payload: Value, info: JobDeadLetterInfo) {
        self.inner.on_dead_letter(context, payload, info).await;
    }
}

#[cfg(test)]
mod tests;
