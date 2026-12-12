#![allow(
    dead_code,
    reason = "the HTTP and job gate constructors require their optional features"
)]

use batter_flags_core::{
    KillSwitch, SnapshotView,
    low_level::{GateReading, HandleRefusal, gate_switch},
};

use super::Flags;
use crate::gate_error::GateError;

#[derive(Clone)]
pub(crate) struct SwitchGate {
    flags: Flags,
    first: KillSwitch,
    rest: Box<[KillSwitch]>,
}

pub(crate) struct GatedView {
    pub(crate) view: SnapshotView,
    pub(crate) reading: GateReading,
}

impl Flags {
    pub(crate) fn gate(&self, switch: &KillSwitch) -> Result<SwitchGate, GateError> {
        SwitchGate::single(self, switch)
            .map_err(|refusal| GateError::refused(switch.key(), refusal))
    }

    pub(crate) fn gate_any(
        &self,
        first: &KillSwitch,
        rest: &[&KillSwitch],
    ) -> Result<SwitchGate, GateError> {
        let mut listed: Vec<&KillSwitch> = Vec::with_capacity(1 + rest.len());
        for switch in std::iter::once(first).chain(rest.iter().copied()) {
            self.check(switch)?;
            if listed.contains(&switch) {
                return Err(GateError::DuplicateSwitch {
                    key: switch.key().clone(),
                });
            }
            listed.push(switch);
        }
        Ok(SwitchGate {
            flags: self.clone(),
            first: first.clone(),
            rest: rest.iter().map(|switch| (*switch).clone()).collect(),
        })
    }

    fn check(&self, switch: &KillSwitch) -> Result<(), GateError> {
        self.reader
            .base()
            .check_switch(switch)
            .map_err(|refusal| GateError::refused(switch.key(), refusal))
    }
}

impl SwitchGate {
    pub(crate) fn single(flags: &Flags, switch: &KillSwitch) -> Result<Self, HandleRefusal> {
        flags.reader.base().check_switch(switch)?;
        Ok(Self {
            flags: flags.clone(),
            first: switch.clone(),
            rest: Box::new([]),
        })
    }

    // Read every switch for its event, even after a trip. A trip takes precedence over waiting
    // for publication.
    pub(crate) fn enter(&self) -> GatedView {
        let view = self.flags.capture();
        let mut deciding = gate_switch(&view, &self.first);
        for switch in &self.rest {
            let reading = gate_switch(&view, switch);
            if precedence(&reading) > precedence(&deciding) {
                deciding = reading;
            }
        }
        GatedView {
            view,
            reading: deciding,
        }
    }
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum GatePriority {
    Open,
    AwaitingReleased,
    AwaitingEngaged,
    AwaitingError,
    Tripped,
}

fn precedence(reading: &GateReading) -> GatePriority {
    match reading {
        GateReading::Open(_) => GatePriority::Open,
        GateReading::AwaitingPublication(decision) => {
            if decision.error().is_some() {
                GatePriority::AwaitingError
            } else if decision.value().is_engaged() {
                GatePriority::AwaitingEngaged
            } else {
                GatePriority::AwaitingReleased
            }
        }
        GateReading::Tripped(_) => GatePriority::Tripped,
    }
}

#[cfg(test)]
mod tests;
