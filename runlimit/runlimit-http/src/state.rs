use runlimit_core::{Admitted, AdmittedView, Allowance, QuotaDenial};

/// Quota state encoded into a `-11` `RateLimit` field, rounding delays up to whole seconds.
/// Converts from an [`Admitted`] outcome (`QuotaState::Exhausted` for shadow denials) or a
/// [`QuotaDenial`] from `runlimit_core::Denial::QuotaExceeded`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QuotaState {
    /// Quota was consumed and the allowance remains available.
    Available(Allowance),
    /// The requested cost exceeded the quota, enforced or shadowed.
    Exhausted(QuotaDenial),
}

impl From<Allowance> for QuotaState {
    fn from(allowance: Allowance) -> Self {
        Self::Available(allowance)
    }
}

impl From<QuotaDenial> for QuotaState {
    fn from(denial: QuotaDenial) -> Self {
        Self::Exhausted(denial)
    }
}

impl From<Admitted> for QuotaState {
    fn from(admitted: Admitted) -> Self {
        match admitted.view() {
            AdmittedView::Allowed { allowance } => Self::Available(allowance),
            AdmittedView::ShadowDenied { denial } => Self::Exhausted(denial),
        }
    }
}

pub(crate) struct ServiceLimit {
    pub(crate) available: u64,
    pub(crate) effective_window: u64,
}

impl QuotaState {
    pub(crate) const fn service_limit(self) -> ServiceLimit {
        match self {
            Self::Available(allowance) => ServiceLimit {
                available: allowance.available(),
                effective_window: allowance.replenishes_after().seconds(),
            },
            Self::Exhausted(denial) => ServiceLimit {
                available: 0,
                effective_window: denial.retry_after().seconds(),
            },
        }
    }
}
