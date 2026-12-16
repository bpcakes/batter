use batter::BoxError;
use batter::axum::AssembledHttp;
use batter::cleanup::CleanupStack;
use batter::lifecycle::{ReadinessApproval, ShutdownHandle};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct ServiceParts {
    pub http: AssembledHttp,
    pub approval: ReadinessApproval,
    pub shutdown: ShutdownHandle,
    pub cleanup: CleanupStack,
}

pub async fn build_service(
    request_budget: Duration,
    work_delay: Duration,
    cleanup_log: Arc<Mutex<Vec<&'static str>>>,
) -> Result<ServiceParts, BoxError> {
    let _ = (request_budget, work_delay, cleanup_log);
    todo!("implement canonical batter HTTP boundary and lifecycle wiring")
}
