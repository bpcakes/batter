//! Route-group gates capture one view per request. Before publication, `start_on_defaults`
//! admits released switches while `unready_until_loaded` disables the group. Probes and
//! metadata fallbacks bypass gating.
//!
//! ```
//! use axum::routing::get;
//! use batter_axum::{GroupPolicy, GuardedRouter, HttpBoundary, RequestPolicy,
//!     ResponseConstructionBudget, RouteGroup};
//! use batter_core::{lifecycle::ShutdownHandle, settings::SettingsSource};
//! use batter_flags::{core::{CatalogBuilder, CivilDate, SafeState, SettingsPrefix, StaleRule,
//!     Toggle}, declared, http::AdmittedFlags};
//! use std::time::Duration;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let (mut catalog, serving, hosted) =
//!     CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
//! let fast = catalog.mode_flag("fast_path", Toggle::Off).declare()?;
//! let halt = catalog.kill_switch("halt", SafeState::Released, StaleRule::HoldLastKnown)
//!     .declare()?;
//! let settings = SettingsSource::from_pairs([("FLAG_FAST_PATH".into(), "on".into())])?;
//! let flags = declared::resolve(catalog.build(), &settings, serving, hosted,
//!     CivilDate::new(2026, 11, 5)?)?.into_flags();
//! let (control, approval) = ShutdownHandle::new_with_readiness_approval();
//! approval.approve();
//! let policy = RequestPolicy::new(control.operation_admission(),
//!     ResponseConstructionBudget::new(Duration::from_secs(1))?);
//! let routes = GuardedRouter::new().route("/work", get(move |flags: AdmittedFlags| {
//!     let fast = fast.clone();
//!     async move { flags.view().evaluate(&fast).variant().to_owned() }
//! }));
//! let client = HttpBoundary::new(policy.clone())
//!     .with_group(RouteGroup::new("work",
//!         GroupPolicy::gated(policy, flags.http_gate(&halt)?), routes))?
//!     .assemble(GuardedRouter::new()).await?.in_process();
//! # let _ = client;
//! # Ok(()) }
//! ```

use axum::{extract::FromRequestParts, http::request::Parts};
use batter_axum::{GateView, Gated, GroupGate, HttpFailure};
use batter_flags_core::{KillSwitch, SnapshotView, low_level::GateReading};

use crate::{Flags, GateError, flags::gate::SwitchGate};

/// Value captured only by the protected HTTP builders. A custom gate returning a native
/// `SnapshotView` cannot satisfy [`AdmittedFlags`].
///
/// ```compile_fail,E0423
/// use batter_flags::{core::SnapshotView, http::RequestFlags};
/// fn forge(view: SnapshotView) { let _ = RequestFlags(view); }
/// ```
///
/// ```compile_fail,E0277
/// use batter_flags::http::RequestFlags;
/// fn cloneable<T: Clone>() {}
/// cloneable::<RequestFlags>();
/// ```
pub struct RequestFlags(SnapshotView);

/// Extracts the protected gate’s original view. Repeated extractions share it. A missing or
/// wrong-typed record returns a sanitized 500 regardless of the group’s renderer.
///
/// ```compile_fail,E0423
/// use batter_axum::GateView;
/// use batter_flags::http::{AdmittedFlags, RequestFlags};
/// fn forge(view: GateView<RequestFlags>) { let _ = AdmittedFlags(view); }
/// ```
pub struct AdmittedFlags(GateView<RequestFlags>);

impl AdmittedFlags {
    /// Borrows the request’s frozen view for evaluation and pinning. This does not recapture or
    /// emit an evaluation event.
    pub fn view(&self) -> &SnapshotView {
        &self.0.value().0
    }
}

impl<S: Send + Sync> FromRequestParts<S> for AdmittedFlags {
    type Rejection = HttpFailure;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        GateView::<RequestFlags>::from_request_parts(parts, state)
            .await
            .map(Self)
    }
}

impl Flags {
    /// Captures a view for [`AdmittedFlags`] without evaluating a switch or withholding work
    /// before publication. Install with `GroupPolicy::gated`.
    pub fn http_view(&self) -> GroupGate {
        let flags = self.clone();
        GroupGate::new(move || Gated::Serve(RequestFlags(flags.capture())))
    }

    /// Disables the group while `switch` is engaged. The handler shares the admitting view.
    /// Later changes cannot interrupt admitted work.
    ///
    /// # Errors
    /// Rejects a foreign or unowned switch.
    pub fn http_gate(&self, switch: &KillSwitch) -> Result<GroupGate, GateError> {
        self.gate(switch).map(http_gate)
    }

    /// Disables the group if any switch is engaged. Reads every switch once from the same view
    /// so each emits an event, even after an earlier switch disables the group.
    ///
    /// # Errors
    /// Rejects foreign, unowned or duplicate switches before any request runs.
    ///
    /// ```compile_fail,E0061
    /// fn empty(flags: &batter_flags::Flags) { flags.http_gate_any(&[]); }
    /// ```
    pub fn http_gate_any(
        &self,
        first: &KillSwitch,
        rest: &[&KillSwitch],
    ) -> Result<GroupGate, GateError> {
        self.gate_any(first, rest).map(http_gate)
    }
}

fn http_gate(gate: SwitchGate) -> GroupGate {
    GroupGate::new(move || {
        let captured = gate.enter();
        match captured.reading {
            GateReading::Open(_) => Gated::Serve(RequestFlags(captured.view)),
            GateReading::Tripped(_) => Gated::Disabled,
            GateReading::AwaitingPublication(decision) => {
                if decision.error().is_some() || decision.value().is_engaged() {
                    Gated::Disabled
                } else {
                    Gated::Serve(RequestFlags(captured.view))
                }
            }
        }
    })
}

#[cfg(test)]
mod tests;
