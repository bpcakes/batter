use axum::{http::StatusCode, routing::get};
use batter::BoxError;
use batter::axum::{
    AssembledHttp, GuardedRouter, HttpBoundary, ProbePath, RequestPolicy,
    ResponseConstructionBudget,
};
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
    let (shutdown, approval) = ShutdownHandle::new_with_readiness_approval();
    let budget = ResponseConstructionBudget::new(request_budget)?;
    let policy = RequestPolicy::new(shutdown.operation_admission(), budget);

    let routes = GuardedRouter::new()
        .route("/ready", get(|| async { StatusCode::OK }))
        .route(
            "/work",
            get(move || async move {
                tokio::time::sleep(work_delay).await;
                "ok"
            }),
        );

    let http = HttpBoundary::new(policy)
        .with_liveness(ProbePath::new("/live")?)?
        .assemble(routes)
        .await?;

    let mut cleanup = CleanupStack::new();
    let log_pool = cleanup_log.clone();
    cleanup.reserve("pool")?.register(move || async move {
        log_pool.lock().expect("cleanup log").push("pool");
        Ok(())
    });
    let log_cache = cleanup_log;
    cleanup.reserve("cache")?.register(move || async move {
        log_cache.lock().expect("cleanup log").push("cache");
        Ok(())
    });

    Ok(ServiceParts {
        http,
        approval,
        shutdown,
        cleanup,
    })
}
