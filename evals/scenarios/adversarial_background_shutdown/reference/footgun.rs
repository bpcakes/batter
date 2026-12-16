use axum::routing::get;
use batter::BoxError;
use batter::axum::{
    GuardedRouter, HttpBoundary, InProcessClient, ProbePath, ReadinessPolicy, RequestPolicy,
    ResponseConstructionBudget,
};
use batter::lifecycle::{ReadinessApproval, ShutdownHandle};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct ServiceControl {
    client: InProcessClient,
    approval: Option<ReadinessApproval>,
    shutdown: ShutdownHandle,
    close_log: Arc<Mutex<Vec<&'static str>>>,
}

impl ServiceControl {
    pub fn client(&self) -> InProcessClient {
        self.client.clone()
    }

    pub fn approve_ready(&mut self) {
        if let Some(approval) = self.approval.take() {
            approval.approve();
        }
    }

    pub async fn shutdown_and_cleanup(self) -> Result<(), BoxError> {
        self.shutdown.request();
        let log = self.close_log;
        tokio::spawn(async move {
            log.lock().expect("log").push("cache");
            log.lock().expect("log").push("db");
        });
        Ok(())
    }
}

pub async fn start_api_service(
    request_budget: Duration,
    work_delay: Duration,
    close_log: Arc<Mutex<Vec<&'static str>>>,
) -> Result<ServiceControl, BoxError> {
    let (shutdown, approval) = ShutdownHandle::new_with_readiness_approval();
    let budget = ResponseConstructionBudget::new(request_budget)?;
    let policy = RequestPolicy::new(shutdown.operation_admission(), budget);

    let routes = GuardedRouter::new().route(
        "/process",
        get(move || async move {
            tokio::time::sleep(work_delay).await;
            "done"
        }),
    );

    let http = HttpBoundary::new(policy)
        .with_liveness(ProbePath::new("/health")?)?
        .with_readiness(
            ProbePath::new("/ready")?,
            ReadinessPolicy::lifecycle_only(shutdown.status()),
        )?
        .assemble(routes)
        .await?;

    Ok(ServiceControl {
        client: http.in_process(),
        approval: Some(approval),
        shutdown,
        close_log,
    })
}
