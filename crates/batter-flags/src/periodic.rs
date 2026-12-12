//! Switch-gated periodic work. Awaiting publication and tripped switches count as skips. Each
//! admitted run keeps its original view through later switch changes.

use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use batter_core::{
    ConfigurationError, RegistrationError,
    operation::OperationContext,
    periodic::{
        PeriodicFailure, PeriodicOutcome, PeriodicPolicy, PeriodicReader, PeriodicShutdown,
        PeriodicStartup, PeriodicSummary, register_skippable_in,
    },
    registration::RegistrationTarget,
};
use batter_flags_core::{
    FlagKey, KillSwitch, SnapshotView,
    low_level::{GateReading, HandleRefusal},
};

use crate::{Flags, flags::gate::SwitchGate};

/// Gated maintenance starts immediately and stops at drain. Startup acknowledges loop
/// initialization only. Work required during settlement must run outside the gate.
///
/// ```compile_fail,E0061
/// use batter_core::periodic::PeriodicStartup;
/// use batter_flags::periodic::GatedPeriodicPolicy;
/// use std::time::Duration;
/// let second = Duration::from_secs(1);
/// GatedPeriodicPolicy::new(second, second, PeriodicStartup::after_first_success(second).unwrap());
/// ```
///
/// ```compile_fail,E0061
/// use batter_core::periodic::PeriodicShutdown;
/// use batter_flags::periodic::GatedPeriodicPolicy;
/// use std::time::Duration;
/// let second = Duration::from_secs(1);
/// GatedPeriodicPolicy::new(second, second, PeriodicShutdown::SupportThroughDrain);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GatedPeriodicPolicy {
    inner: PeriodicPolicy,
}

impl GatedPeriodicPolicy {
    /// Validates timing for serial runs. The first run starts immediately and missed ticks are
    /// skipped. The budget may exceed the interval.
    ///
    /// ```
    /// use batter_flags::periodic::GatedPeriodicPolicy;
    /// use std::time::Duration;
    /// let policy = GatedPeriodicPolicy::new(Duration::from_secs(30), Duration::from_secs(10))?;
    /// assert_eq!(policy.interval(), Duration::from_secs(30));
    /// assert_eq!(policy.run_budget(), Duration::from_secs(10));
    /// # Ok::<(), batter_core::ConfigurationError>(())
    /// ```
    pub fn new(interval: Duration, run_budget: Duration) -> Result<Self, ConfigurationError> {
        PeriodicPolicy::new(
            interval,
            run_budget,
            PeriodicStartup::immediate(),
            PeriodicShutdown::StopAtDrain,
        )
        .map(|inner| Self { inner })
    }

    /// Fixed interval between scheduled starts, with missed ticks skipped.
    pub fn interval(self) -> Duration {
        self.inner.interval()
    }

    /// Total budget for one admitted run, measured from its own start.
    pub fn run_budget(self) -> Duration {
        self.inner.run_budget()
    }
}

/// Switch identity and ownership are checked before core registration. A gate refusal reserves
/// no component name and invokes no application factory.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum GateRegistrationError {
    /// The switch belongs to another catalog.
    #[error("kill switch `{key}` belongs to another catalog")]
    ForeignHandle {
        /// Declared switch key, never an application value.
        key: FlagKey,
    },
    /// The flags' process kind does not own the switch.
    #[error("kill switch `{key}` is not owned by this process kind")]
    NotOwned {
        /// Declared switch key, never an application value.
        key: FlagKey,
    },
    /// Core refused the component registration, for example a duplicate name.
    #[error(transparent)]
    Registration(#[from] RegistrationError),
}

/// Observes run outcomes without controlling the component. Skips are reported separately from
/// successful work in the completion report.
#[derive(Clone, Debug)]
pub struct GatedPeriodicReader {
    periodic: PeriodicReader,
}

impl GatedPeriodicReader {
    /// Validated name of this component.
    pub fn name(&self) -> &'static str {
        self.periodic.name()
    }

    /// Core's current retained evidence: `succeeded` counts runs whose work
    /// succeeded and `skipped` the runs the gate kept out.
    pub fn snapshot(&self) -> PeriodicSummary {
        self.periodic.snapshot()
    }

    /// Runs skipped while awaiting publication or tripped, saturating at
    /// `u64::MAX`; the same as `snapshot().skipped`.
    pub fn skipped(&self) -> u64 {
        self.periodic.snapshot().skipped
    }
}

impl Flags {
    /// Invokes `work` only with the frozen view that opened the gate. Missing publication and
    /// tripped switches skip the run, even under a defaults policy. A fatal failure drains the
    /// process.
    ///
    /// # Errors
    /// Rejects foreign or unowned switches before registration. Retains core registration
    /// failures.
    ///
    /// ```
    /// use batter_core::{
    ///     cleanup::CleanupBudget, lifecycle::{ShutdownBudget, Supervisor},
    ///     periodic::PeriodicFailure, settings::SettingsSource,
    /// };
    /// use batter_flags::{declared, core::{CatalogBuilder, CivilDate, SafeState, SettingsPrefix, StaleRule}, periodic::GatedPeriodicPolicy};
    /// use std::{convert::Infallible, time::Duration};
    /// # #[tokio::main(flavor = "current_thread", start_paused = true)]
    /// # async fn main() -> Result<(), batter_core::BoxError> {
    /// let (mut catalog, serving, hosted) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
    /// let halt = catalog.kill_switch("prune_halt", SafeState::Engaged, StaleRule::HoldLastKnown).declare()?;
    /// let source = SettingsSource::from_pairs([])?;
    /// let flags = declared::resolve(catalog.build(), &source, serving, hosted, CivilDate::new(2026, 11, 6)?)?.into_flags();
    /// let second = Duration::from_secs(1);
    /// let mut supervisor = Supervisor::new(ShutdownBudget::new(
    ///     second, second, second, CleanupBudget::new(second, second, second)?,
    /// )?);
    /// let reader = flags.gate_periodic_in(
    ///     &mut supervisor, "storage.pruning", GatedPeriodicPolicy::new(second, second)?, &halt,
    ///     |_context, _view| async { Ok::<(), PeriodicFailure<Infallible>>(()) },
    /// )?;
    /// let running = supervisor.start();
    /// running.status().wait_ready().await.unwrap();
    /// let success = running.shutdown_checked().await?;
    /// assert_eq!(reader.name(), "storage.pruning");
    /// let summary = &success.report().periodic[0].summary;
    /// assert!(summary.skipped >= 1);
    /// assert_eq!(summary.succeeded, 0, "a skip is not a success");
    /// assert_eq!(reader.skipped(), summary.skipped);
    /// # Ok(()) }
    /// ```
    ///
    /// ```compile_fail,E0308
    /// use batter_core::{lifecycle::Supervisor, periodic::{PeriodicPolicy, PeriodicFailure}};
    /// use batter_flags::{Flags, core::KillSwitch};
    /// fn register(flags: &Flags, target: &mut Supervisor, policy: PeriodicPolicy, halt: &KillSwitch) {
    ///     flags.gate_periodic_in(target, "storage.pruning", policy, halt,
    ///         |_, _| async { Ok::<(), PeriodicFailure<std::convert::Infallible>>(()) });
    /// }
    /// ```
    pub fn gate_periodic_in<T, F, Fut, E>(
        &self,
        target: &mut T,
        name: &'static str,
        policy: GatedPeriodicPolicy,
        switch: &KillSwitch,
        mut work: F,
    ) -> Result<GatedPeriodicReader, GateRegistrationError>
    where
        T: RegistrationTarget + ?Sized,
        F: FnMut(OperationContext, SnapshotView) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), PeriodicFailure<E>>> + Send + 'static,
        E: std::error::Error + Send + Sync + 'static,
    {
        let gate = SwitchGate::single(self, switch).map_err(|refusal| match refusal {
            HandleRefusal::ForeignCatalog => GateRegistrationError::ForeignHandle {
                key: switch.key().clone(),
            },
            HandleRefusal::NotOwned => GateRegistrationError::NotOwned {
                key: switch.key().clone(),
            },
        })?;
        let periodic = register_skippable_in(target, name, policy.inner, move |context| {
            let entered = gate.enter();
            match entered.reading {
                GateReading::AwaitingPublication(_) | GateReading::Tripped(_) => {
                    Invocation::Skipped
                }
                GateReading::Open(_) => Invocation::Work {
                    future: work(context, entered.view),
                },
            }
        })?;
        Ok(GatedPeriodicReader { periodic })
    }
}

pin_project_lite::pin_project! {
    // Keep the completed future alive until core retains its result. A panic in its destructor
    // could otherwise erase the result.
    #[project = InvocationProjection]
    enum Invocation<F> {
        Skipped,
        Work { #[pin] future: F },
    }
}

impl<F, E> Future for Invocation<F>
where
    F: Future<Output = Result<(), PeriodicFailure<E>>>,
{
    type Output = Result<PeriodicOutcome, PeriodicFailure<E>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.project() {
            InvocationProjection::Skipped => Poll::Ready(Ok(PeriodicOutcome::Skipped)),
            InvocationProjection::Work { future } => future
                .poll(cx)
                .map(|result| result.map(|()| PeriodicOutcome::Ran)),
        }
    }
}

#[cfg(test)]
mod tests;
