use axum::{
    extract::State,
    response::{IntoResponse, Response},
    routing::get,
};
use batter::BoxError;
use batter::axum::{
    AdmittedRequest, AssembledHttp, GuardedRouter, HttpBoundary, ProbePath, ReadinessPolicy,
    RequestPolicy, ResponseConstructionBudget,
};
use batter::cleanup::CleanupStack;
use batter::lifecycle::{ReadinessApproval, ShutdownHandle};
use batter::operation::OperationError;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct ServiceParts {
    pub http: AssembledHttp,
    pub approval: ReadinessApproval,
    pub shutdown: ShutdownHandle,
    pub cleanup: CleanupStack,
}

#[derive(Clone)]
struct WorkState {
    delay: Duration,
}

async fn work_handler(State(state): State<WorkState>, admitted: AdmittedRequest) -> Response {
    match admitted
        .context()
        .run("eval.work", |_| async move {
            tokio::time::sleep(state.delay).await;
            Ok::<_, Infallible>("ok")
        })
        .await
    {
        Ok(body) => body.into_response(),
        Err(OperationError::Interrupted(reason)) => admitted.interruption_responder().render(reason),
        Err(OperationError::Failed(never)) => match never {},
    }
}

pub async fn build_service(
    request_budget: Duration,
    work_delay: Duration,
    cleanup_log: Arc<Mutex<Vec<&'static str>>>,
) -> Result<ServiceParts, BoxError> {
    let (shutdown, approval) = ShutdownHandle::new_with_readiness_approval();
    let budget = ResponseConstructionBudget::new(request_budget)?;
    let policy = RequestPolicy::new(shutdown.operation_admission(), budget).with_infrastructure_json();

    let routes = GuardedRouter::new()
        .route("/work", get(work_handler))
        .with_state(WorkState { delay: work_delay });

    let http = HttpBoundary::new(policy)
        .with_liveness(ProbePath::new("/live")?)?
        .with_readiness(
            ProbePath::new("/ready")?,
            ReadinessPolicy::lifecycle_only(shutdown.status()),
        )?
        .assemble(routes)
        .await?;

    let mut cleanup = CleanupStack::new();
    let log_cache = cleanup_log.clone();
    cleanup.reserve("cache")?.register(move || async move {
        log_cache.lock().expect("cleanup log").push("cache");
        Ok(())
    });
    let log_pool = cleanup_log;
    cleanup.reserve("pool")?.register(move || async move {
        log_pool.lock().expect("cleanup log").push("pool");
        Ok(())
    });

    Ok(ServiceParts {
        http,
        approval,
        shutdown,
        cleanup,
    })
}
