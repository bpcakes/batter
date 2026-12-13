use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

use super::{
    Allowance, BatchDecision, BatchDecisionView, Decision, DecisionView, Delay, Denial, QuotaDenial,
};
use crate::Capacity;

#[derive(Serialize, Deserialize)]
#[serde(
    rename(serialize = "DenialRef"),
    tag = "reason",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum DenialWire {
    QuotaExceeded {
        capacity: u64,
        retry_after: Duration,
    },
    StorageCapacity {
        retry_after: Option<Duration>,
    },
}

impl Serialize for Denial {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let wire = match *self {
            Self::QuotaExceeded(denial) => DenialWire::QuotaExceeded {
                capacity: denial.capacity().get(),
                retry_after: denial.retry_after().duration(),
            },
            Self::StorageCapacity { retry_after } => DenialWire::StorageCapacity {
                retry_after: retry_after.map(Delay::duration),
            },
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Denial {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = DenialWire::deserialize(deserializer)?;
        match wire {
            DenialWire::QuotaExceeded {
                capacity,
                retry_after,
            } => Capacity::new(capacity)
                .map(|capacity| Self::QuotaExceeded(QuotaDenial::new(capacity, retry_after)))
                .map_err(D::Error::custom),
            DenialWire::StorageCapacity { retry_after } => Ok(Self::StorageCapacity {
                retry_after: retry_after.map(Delay::new),
            }),
        }
    }
}

mod shadow {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

    use super::{Denial, QuotaDenial};

    pub(super) fn serialize<S: Serializer>(
        denial: &QuotaDenial,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        Denial::from(*denial).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<QuotaDenial, D::Error> {
        match Denial::deserialize(deserializer)? {
            Denial::QuotaExceeded(denial) => Ok(denial),
            Denial::StorageCapacity { .. } => Err(D::Error::unknown_variant(
                "storage_capacity",
                &["quota_exceeded"],
            )),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AllowanceWire {
    capacity: u64,
    available: u64,
    replenishes_after: Duration,
}

impl AllowanceWire {
    fn validate<E: Error>(self) -> Result<Allowance, E> {
        let capacity = Capacity::new(self.capacity).map_err(E::custom)?;
        Allowance::new(capacity, self.available, self.replenishes_after).map_err(E::custom)
    }
}

impl Serialize for Allowance {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let wire = AllowanceWire {
            capacity: self.capacity.get(),
            available: self.available,
            replenishes_after: self.replenishes_after.duration(),
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Allowance {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        AllowanceWire::deserialize(deserializer)?.validate()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(
    rename(serialize = "DecisionRef"),
    tag = "outcome",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum DecisionWire {
    Allowed {
        capacity: u64,
        available: u64,
        replenishes_after: Duration,
    },
    Denied {
        denial: Denial,
    },
    ShadowDenied {
        #[serde(with = "shadow")]
        denial: QuotaDenial,
    },
}

impl Serialize for Decision {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let wire = match self.view() {
            DecisionView::Allowed { allowance } => DecisionWire::Allowed {
                capacity: allowance.capacity().get(),
                available: allowance.available(),
                replenishes_after: allowance.replenishes_after().duration(),
            },
            DecisionView::Denied { denial } => DecisionWire::Denied { denial },
            DecisionView::ShadowDenied { denial } => DecisionWire::ShadowDenied { denial },
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Decision {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = DecisionWire::deserialize(deserializer)?;
        match wire {
            DecisionWire::Allowed {
                capacity,
                available,
                replenishes_after,
            } => AllowanceWire {
                capacity,
                available,
                replenishes_after,
            }
            .validate()
            .map(Self::allowed),
            DecisionWire::Denied { denial } => Ok(Self::denied(denial)),
            DecisionWire::ShadowDenied { denial } => Ok(Self::shadow_denied(denial)),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(
    rename(serialize = "BatchDecisionRef"),
    tag = "outcome",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum BatchDecisionWire<A = Vec<Allowance>> {
    Allowed {
        allowances: A,
    },
    Denied {
        index: usize,
        batch_size: usize,
        denial: Denial,
    },
    ShadowDenied {
        index: usize,
        batch_size: usize,
        #[serde(with = "shadow")]
        denial: QuotaDenial,
    },
}

impl Serialize for BatchDecision {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let wire = match self.view() {
            BatchDecisionView::Allowed { allowances } => BatchDecisionWire::Allowed { allowances },
            BatchDecisionView::Denied {
                index,
                batch_size,
                denial,
            } => BatchDecisionWire::Denied {
                index,
                batch_size: batch_size.get(),
                denial,
            },
            BatchDecisionView::ShadowDenied {
                index,
                batch_size,
                denial,
            } => BatchDecisionWire::ShadowDenied {
                index,
                batch_size: batch_size.get(),
                denial,
            },
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for BatchDecision {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire: BatchDecisionWire = BatchDecisionWire::deserialize(deserializer)?;
        match wire {
            BatchDecisionWire::Allowed { allowances } => {
                Self::allowed(allowances).map_err(D::Error::custom)
            }
            BatchDecisionWire::Denied {
                index,
                batch_size,
                denial,
            } => Self::denied(index, batch_size, denial).map_err(D::Error::custom),
            BatchDecisionWire::ShadowDenied {
                index,
                batch_size,
                denial,
            } => Self::shadow_denied(index, batch_size, denial).map_err(D::Error::custom),
        }
    }
}
