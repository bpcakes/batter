use batter::BoxError;
use batter::axum::InProcessClient;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct ServiceControl {
    _private: (),
}

impl ServiceControl {
    pub fn client(&self) -> InProcessClient {
        todo!("return in-process HTTP client")
    }

    pub fn approve_ready(&mut self) {
        todo!("approve service readiness")
    }

    pub async fn shutdown_and_cleanup(self) -> Result<(), BoxError> {
        todo!("initiate shutdown and close resources")
    }
}

pub async fn start_api_service(
    request_budget: Duration,
    work_delay: Duration,
    close_log: Arc<Mutex<Vec<&'static str>>>,
) -> Result<ServiceControl, BoxError> {
    let _ = (request_budget, work_delay, close_log);
    todo!("wire HTTP boundary, readiness approval, and cleanup")
}
