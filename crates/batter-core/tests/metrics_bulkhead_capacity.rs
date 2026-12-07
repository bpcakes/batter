//! This executable owns the process-wide bulkhead name table exclusively.
#![cfg(feature = "metrics")]
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]
#[path = "metrics/capture.rs"]
mod capture;
use batter_core::{operation::OperationOwner, telemetry::metrics::*};
use capture::Capture;
use std::{convert::Infallible, time::Duration};

#[tokio::test]
async fn overflow_bulkheads_aggregate_capacity_and_withdraw_without_losing_small_members() {
    use batter_core::admission::{Admission, Bulkhead, BulkheadCapacity};
    let capture = Capture::unbounded();
    let _recorder = facade::set_default_local_recorder(&capture);
    let context = OperationOwner::new(Duration::from_secs(5))
        .unwrap()
        .into_context();
    let mut bulkheads = Vec::new();
    for index in 0..NAME_CAPACITY * 2 {
        let name = String::leak(format!("capacity.n{index}"));
        let bulkhead = Bulkhead::named(BulkheadCapacity::new(1).unwrap(), name).unwrap();
        bulkhead
            .run(&context, Admission::Reject, "capacity.work", |_| async {
                Ok::<_, Infallible>(())
            })
            .await
            .unwrap();
        bulkheads.push(bulkhead);
    }
    let labels = [("bulkhead", OVERFLOW_NAME)];
    assert_eq!(
        capture.gauge(BULKHEAD_CAPACITY, &labels),
        NAME_CAPACITY as f64
    );
    assert_eq!(capture.gauge(BULKHEAD_OCCUPIED, &labels), 0.0);
    drop(bulkheads);
    assert_eq!(capture.gauge(BULKHEAD_CAPACITY, &labels), 0.0);
    assert!(capture.series().len() <= MAX_SERIES);
}
