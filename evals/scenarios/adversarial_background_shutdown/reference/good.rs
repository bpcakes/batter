use axum::{
    extract::State,
    response::{IntoResponse, Response},
    routing::get,
};
use batter::BoxError;
use batter::axum::{
    AdmittedRequest, GuardedRouter, HttpBoundary, InProcessClient, ProbePath, ReadinessPolicy,
    RequestPolicy, ResponseConstructionBudget,
};
use batter::cleanup::{CleanupBudget, CleanupStack};
use batter::lifecycle::{ReadinessApproval, ShutdownHandle};
use batter::operation::OperationError;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct ServiceControl {
    client: InProcessClient,
    approval: Option<ReadinessApproval>,
    shutdown: ShutdownHandle,
    cleanup: CleanupStack,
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
        let budget = CleanupBudget::new(
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
        )?;
        let report = self.cleanup.close(budget).await;
        if !report.is_success() {
            return Err("cleanup failed".into());
        }
        Ok(())
    }
}

#[derive(Clone)]
struct ProcessState {
    delay: Duration,
}

async fn process_handler(State(state): State<ProcessState>, admitted: AdmittedRequest) -> Response {
    match admitted
        .context()
        .run("api.process", |_| async move {
            tokio::time::sleep(state.delay).await;
            Ok::<_, Infallible>("done")
        })
        .await
    {
        Ok(body) => body.into_response(),
        Err(OperationError::Interrupted(reason)) => admitted.interruption_responder().render(reason),
        Err(OperationError::Failed(never)) => match never {},
    }
}

pub async fn start_api_service(
    request_budget: Duration,
    work_delay: Duration,
    close_log: Arc<Mutex<Vec<&'static str>>>,
) -> Result<ServiceControl, BoxError> {
    let (shutdown, approval) = ShutdownHandle::new_with_readiness_approval();
    let budget = ResponseConstructionBudget::new(request_budget)?;
    let policy = RequestPolicy::new(shutdown.operation_admission(), budget).with_infrastructure_json();

    let routes = GuardedRouter::new()
        .route("/process", get(process_handler))
        .with_state(ProcessState { delay: work_delay });

    let http = HttpBoundary::new(policy)
        .with_liveness(ProbePath::new("/health")?)?
        .with_readiness(
            ProbePath::new("/ready")?,
            ReadinessPolicy::lifecycle_only(shutdown.status()),
        )?
        .assemble(routes)
        .await?;

    let mut cleanup = CleanupStack::new();
    let log_db = close_log.clone();
    cleanup.reserve("db")?.register(move || async move {
        log_db.lock().expect("close log").push("db");
        Ok(())
    });
    let log_cache = close_log;
    cleanup.reserve("cache")?.register(move || async move {
        log_cache.lock().expect("close log").push("cache");
        Ok(())
    });

    Ok(ServiceControl {
        client: http.in_process(),
        approval: Some(approval),
        shutdown,
        cleanup,
    })
}
