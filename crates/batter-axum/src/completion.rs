use crate::{Completion, RenderedInterruption, RequestInterruptionResponder};
use axum::response::Response;
use batter_core::operation::{
    Interruption, OperationContext, OperationError, low_level::ResolvedOutcome,
};
use std::sync::Weak;

/// An owned decision for [typed admission](crate::low_level::admit_response).
/// Use `response.into()` for ordinary results, [`RequestInterruptionResponder::acknowledge_response`]
/// for confirmed writes or [`RequestInterruptionResponder::render_admission_response`] for interruptions.
///
/// ```compile_fail,E0277
/// use axum::response::IntoResponse;
/// use batter_axum::AdmissionResponse;
/// fn ordinary_handler_result<T: IntoResponse>() {}
/// ordinary_handler_result::<AdmissionResponse>();
/// ```
#[must_use = "return the decision to admission"]
pub struct AdmissionResponse {
    response: Response,
    decision: Decision,
}

enum Decision {
    Ordinary,
    Acknowledged(Weak<Completion>),
    Interrupted(Weak<Completion>, Interruption),
}

impl From<Response> for AdmissionResponse {
    fn from(response: Response) -> Self {
        Self::typed(response, Decision::Ordinary)
    }
}

impl AdmissionResponse {
    /// Recover the ordinary response for further changes, relinquishing any typed decision.
    pub fn into_unacknowledged(self) -> Response {
        self.response
    }

    fn typed(mut response: Response, decision: Decision) -> Self {
        // A raw marker can travel with cloned or moved extensions, even across requests.
        response.extensions_mut().remove::<RenderedInterruption>();
        Self { response, decision }
    }

    pub(crate) fn from_middleware(mut response: Response, owner: Weak<Completion>) -> Self {
        let decision = match response.extensions_mut().remove::<RenderedInterruption>() {
            Some(RenderedInterruption(reason)) => Decision::Interrupted(owner, reason),
            None => Decision::Ordinary,
        };
        Self { response, decision }
    }

    pub(crate) fn acknowledged_by(
        mut self,
        owner: Weak<Completion>,
        acknowledges: impl FnOnce(&Response) -> bool,
    ) -> Self {
        let mut acknowledged = false;
        if matches!(self.decision, Decision::Ordinary) {
            // A panic in the rule counts as a refusal, so the answer is judged like any other.
            crate::unwind::isolate(|| acknowledged = acknowledges(&self.response));
        }
        if acknowledged {
            self.decision = Decision::Acknowledged(owner);
        }
        self
    }

    fn ordinary(self) -> Self {
        Self {
            decision: Decision::Ordinary,
            ..self
        }
    }
}

pub(crate) fn resolve_response(
    result: Result<AdmissionResponse, OperationError<Interruption>>,
    responder: &RequestInterruptionResponder,
    context: &OperationContext,
) -> ResolvedOutcome<AdmissionResponse> {
    let reason = match result {
        Ok(response) => match &response.decision {
            Decision::Acknowledged(owner) if owner.ptr_eq(&responder.completion) => {
                return ResolvedOutcome::Succeeded(response);
            }
            Decision::Interrupted(owner, reason) if owner.ptr_eq(&responder.completion) => {
                // Consume the interruption here. Only acknowledgements cross policy boundaries.
                return ResolvedOutcome::Interrupted {
                    reason: *reason,
                    value: response.ordinary(),
                };
            }
            _ => match context.check() {
                Ok(()) => return ResolvedOutcome::Succeeded(response.ordinary()),
                Err(reason) => reason,
            },
        },
        Err(OperationError::Interrupted(reason) | OperationError::Failed(reason)) => reason,
    };
    ResolvedOutcome::Interrupted {
        reason,
        value: responder.render_response(reason).into(),
    }
}

impl RequestInterruptionResponder {
    /// Return a confirmed write's receipt through the current group of explicitly nested policies.
    /// This declares success regardless of response extensions. Use [`Self::render_admission_response`]
    /// for an interruption.
    pub fn acknowledge_response(&self, response: Response) -> AdmissionResponse {
        AdmissionResponse::typed(response, Decision::Acknowledged(self.completion.clone()))
    }

    /// Render a typed interruption under this policy. Its reason takes precedence over a
    /// simultaneous timeout at this admission. Enclosing policies check their own budgets.
    ///
    /// ```compile_fail,E0308
    /// use batter_axum::RequestInterruptionResponder;
    /// use batter_core::operation::Interruption;
    /// fn conflicting_decisions(responder: &RequestInterruptionResponder) {
    ///     let interruption = responder.render_admission_response(Interruption::Cancelled);
    ///     responder.acknowledge_response(interruption);
    /// }
    /// ```
    pub fn render_admission_response(&self, reason: Interruption) -> AdmissionResponse {
        AdmissionResponse::typed(
            self.render_response(reason),
            Decision::Interrupted(self.completion.clone(), reason),
        )
    }
}
