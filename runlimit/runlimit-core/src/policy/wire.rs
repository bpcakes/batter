use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

use super::{FixedWindowPolicy, GcraPolicy, QuotaMode};
use crate::{PolicyId, ScopeId};

#[derive(Serialize, Deserialize)]
#[serde(rename(serialize = "FixedWindowPolicyRef"), deny_unknown_fields)]
struct FixedWindowPolicyWire<I = PolicyId, S = ScopeId> {
    id: I,
    scope: S,
    limit: u64,
    window_millis: u64,
    #[serde(default)]
    quota_mode: QuotaMode,
}

impl Serialize for FixedWindowPolicy {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        FixedWindowPolicyWire {
            id: self.id(),
            scope: self.scope(),
            limit: self.limit().get(),
            window_millis: self.window().millis(),
            quota_mode: self.quota_mode(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for FixedWindowPolicy {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire: FixedWindowPolicyWire = FixedWindowPolicyWire::deserialize(deserializer)?;
        Self::new(
            wire.id,
            wire.scope,
            wire.limit,
            Duration::from_millis(wire.window_millis),
        )
        .map(|policy| policy.with_quota_mode(wire.quota_mode))
        .map_err(D::Error::custom)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename(serialize = "GcraPolicyRef"), deny_unknown_fields)]
struct GcraPolicyWire<I = PolicyId, S = ScopeId> {
    id: I,
    scope: S,
    quota: u64,
    period_millis: u64,
    burst_capacity: u64,
    #[serde(default)]
    quota_mode: QuotaMode,
}

impl Serialize for GcraPolicy {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        GcraPolicyWire {
            id: self.id(),
            scope: self.scope(),
            quota: self.quota().get(),
            period_millis: self.period().millis(),
            burst_capacity: self.burst_capacity().get(),
            quota_mode: self.quota_mode(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for GcraPolicy {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire: GcraPolicyWire = GcraPolicyWire::deserialize(deserializer)?;
        Self::new(
            wire.id,
            wire.scope,
            wire.quota,
            Duration::from_millis(wire.period_millis),
            wire.burst_capacity,
        )
        .map(|policy| policy.with_quota_mode(wire.quota_mode))
        .map_err(D::Error::custom)
    }
}
