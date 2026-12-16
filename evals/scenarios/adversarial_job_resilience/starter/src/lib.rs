use batter::BoxError;
use batter::runledger::native::core::jobs::JobHandler;
use std::time::Duration;

pub fn build_sync_handler(work_delay: Duration) -> Result<Box<dyn JobHandler>, BoxError> {
    let _ = work_delay;
    todo!("build resilient payments.sync job handler using batter")
}
