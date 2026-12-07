//! Feature-independent, private response-construction ownership.

#[cfg(feature = "metrics")]
mod enabled;
#[cfg(feature = "metrics")]
pub(super) use enabled::Observation;

#[cfg(not(feature = "metrics"))]
pub(super) struct Observation;
#[cfg(not(feature = "metrics"))]
impl Observation {
    pub(super) fn new(_: &'static str, _: Option<&axum::extract::MatchedPath>) -> Self {
        Self
    }
    pub(super) fn responded(self, _: axum::http::StatusCode) {}
}
