use tokio::task::JoinError;

// JoinError's Display and Debug include the panic payload. Expand at the call
// site so tracing retains the target of the task's owner.
macro_rules! log_join_error {
    ($level:ident, $error:expr, $($event:tt)+) => {{
        let error: &tokio::task::JoinError = $error;
        tracing::$level!(
            task_id = %error.id(),
            is_panic = error.is_panic(),
            is_cancelled = error.is_cancelled(),
            $($event)+
        );
    }};
}
pub(crate) use log_join_error;

pub(crate) fn join_failure_description(error: &JoinError) -> &'static str {
    if error.is_panic() {
        "panicked"
    } else if error.is_cancelled() {
        "was cancelled"
    } else {
        "join failed"
    }
}
