use super::SnapshotView;
use crate::{
    decision::{Decision, ErrorCause, Layer, Source, SwitchState},
    events::Surface,
    handle::KillSwitch,
};

/// Switch reading for a gate. Distinguishes waiting for the first publication from an engaged
/// switch so each surface can apply its startup policy.
///
/// ```
/// use batter_flags_core::{
///     CatalogBuilder, Freshness, PrePublication, SafeState, SettingsPrefix, StaleRule,
///     low_level::{BaseBuilder, GateReading, gate_switch},
/// };
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let (mut catalog, serving, _) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
/// let halt = catalog
///     .kill_switch("halt", SafeState::Released, StaleRule::HoldLastKnown)
///     .declare()?;
/// let base = BaseBuilder::new(catalog.build(), serving)?.finish();
///
/// let view = base.not_loaded_view(PrePublication::Unready, Freshness::Fresh);
/// assert!(matches!(gate_switch(&view, &halt), GateReading::AwaitingPublication(_)));
///
/// assert!(matches!(gate_switch(&base.declared_view(), &halt), GateReading::Open(_)));
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
#[must_use = "a gate reading says whether the gated work may run"]
pub enum GateReading {
    /// No snapshot has been published. The surface chooses whether to wait or serve startup
    /// defaults. A settings floor takes precedence and reports [`Tripped`](Self::Tripped).
    AwaitingPublication(Decision<SwitchState>),
    /// The switch is released.
    Open(Decision<SwitchState>),
    /// The switch is engaged or cannot be evaluated for this process. Foreign and unowned
    /// handles close the gate and retain the error cause in the decision.
    Tripped(Decision<SwitchState>),
}

impl GateReading {
    /// The decision behind the reading: its layer, reason and source.
    pub fn decision(&self) -> &Decision<SwitchState> {
        match self {
            Self::AwaitingPublication(decision)
            | Self::Open(decision)
            | Self::Tripped(decision) => decision,
        }
    }

    /// Consumes the reading into its decision.
    pub fn into_decision(self) -> Decision<SwitchState> {
        match self {
            Self::AwaitingPublication(decision)
            | Self::Open(decision)
            | Self::Tripped(decision) => decision,
        }
    }

    fn classify(decision: Decision<SwitchState>) -> Self {
        let unanswerable = matches!(
            decision.error(),
            Some(ErrorCause::ForeignCatalog | ErrorCause::NotOwned)
        );
        let unpublished = matches!(decision.source(), Source::NotLoaded { .. });
        if unanswerable {
            Self::Tripped(decision)
        } else if unpublished && decision.layer() != &Layer::Floor {
            Self::AwaitingPublication(decision)
        } else if decision.value().is_engaged() {
            Self::Tripped(decision)
        } else {
            Self::Open(decision)
        }
    }
}

/// Classifies [`SnapshotView::switch`] for HTTP, job and periodic gates. Reports an engaged
/// switch at INFO and a released switch at DEBUG.
pub fn gate_switch(view: &SnapshotView, switch: &KillSwitch) -> GateReading {
    let decision = view.switch_decision(switch);
    let surface = if decision.value().is_engaged() {
        Surface::GateEngaged
    } else {
        Surface::GateReleased
    };
    view.report(switch.handle(), &decision, surface);
    GateReading::classify(decision)
}
