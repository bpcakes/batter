use crate::CorrelationId;
use batter_core::{lifecycle::ShutdownSignal, operation::OperationContext};
use std::fmt;

/// Execution scope passed to a streaming response body in place of the request's context.
/// Constructed only by `AdmittedRequest::into_streaming_response`.
///
/// ```compile_fail,E0451
/// use batter_axum::{BodyScope, CorrelationId};
/// use batter_core::{lifecycle::ShutdownSignal, operation::OperationContext};
///
/// fn forge(
///     context: OperationContext,
///     shutdown: ShutdownSignal,
///     correlation_id: CorrelationId,
/// ) -> BodyScope {
///     BodyScope { context, shutdown, correlation_id }
/// }
/// ```
pub struct BodyScope {
    pub(super) context: OperationContext,
    pub(super) shutdown: ShutdownSignal,
    pub(super) correlation_id: CorrelationId,
}

impl BodyScope {
    /// The body's operation context, bounded by the total budget and cancelled on forced
    /// cancellation or body end (not handler return). Run stream steps through it and return an
    /// error rather than ending normally if interrupted.
    pub fn context(&self) -> &OperationContext {
        &self.context
    }

    /// Read-only drain and forced-cancellation signal for the response body. Ending on
    /// [`ShutdownSignal::draining`] is optional; forced cancellation always ends the body.
    pub fn shutdown(&self) -> &ShutdownSignal {
        &self.shutdown
    }

    /// The server-generated correlation of the request this body answers.
    pub fn correlation_id(&self) -> &CorrelationId {
        &self.correlation_id
    }
}

impl fmt::Debug for BodyScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BodyScope")
            .field("context", &self.context)
            .field("correlation_id", &self.correlation_id)
            .finish_non_exhaustive()
    }
}
