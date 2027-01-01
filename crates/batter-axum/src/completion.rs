use crate::{Completion, RequestInterruptionResponder};
use axum::response::Response;
use std::sync::Weak;

/// An owned decision for [`low_level::admit_response`](crate::low_level::admit_response).
/// Use `response.into()` for an ordinary response or
/// [`RequestInterruptionResponder::acknowledge_response`] for a confirmed write.
///
/// ```compile_fail,E0277
/// use axum::response::IntoResponse;
/// use batter_axum::AdmissionResponse;
/// fn ordinary_handler_result<T: IntoResponse>() {}
/// ordinary_handler_result::<AdmissionResponse>();
/// ```
#[must_use = "return the decision to admission"]
pub struct AdmissionResponse {
    pub(crate) response: Response,
    pub(crate) acknowledged: Option<Weak<Completion>>,
}

impl From<Response> for AdmissionResponse {
    fn from(response: Response) -> Self {
        Self {
            response,
            acknowledged: None,
        }
    }
}

impl AdmissionResponse {
    /// Recover the ordinary response for further changes, relinquishing any acknowledgement.
    pub fn into_unacknowledged(self) -> Response {
        self.response
    }
}

impl RequestInterruptionResponder {
    /// Hand a confirmed write's response to typed admission. It survives final-poll interruption
    /// within this group of explicitly nested policies. [`Self::render`] takes precedence.
    pub fn acknowledge_response(&self, response: Response) -> AdmissionResponse {
        AdmissionResponse {
            response,
            acknowledged: Some(self.completion.clone()),
        }
    }
}
