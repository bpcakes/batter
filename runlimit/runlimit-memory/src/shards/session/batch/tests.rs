use std::{cell::Cell, time::Duration};

use runlimit_core::{BatchDecisionView, Check, Denial};

use super::BoundedShards;
use crate::{
    MemoryStoreConfig,
    shards::{execute_batch, execute_check},
    store::FixedWindowAlgorithm,
    test_support::{ManualClock, fixed_window, subject},
};

thread_local! { static EVALUATIONS: Cell<usize> = const { Cell::new(0) }; }

pub(super) fn count_evaluation() {
    EVALUATIONS.update(|count| count + 1);
}

#[test]
fn fixed_window_stops_quota_lookups_on_both_quota_and_capacity_denials() {
    let clock = ManualClock::default();
    let config = MemoryStoreConfig::new(3).unwrap();
    let shards = BoundedShards::new(config);
    let policy = fixed_window("batch.denial", "client", 2, Duration::from_secs(60));
    let [available, exhausted, occupied, new_key] =
        [1, 2, 3, 4].map(|n| Check::new(subject(n).bind(&policy)));
    for check in [available, exhausted, exhausted, occupied] {
        assert!(
            execute_check::<FixedWindowAlgorithm, _>(&shards, &clock, None, &check)
                .unwrap()
                .permits_request()
        );
    }
    for (first, capacity_denied) in [(exhausted, false), (new_key, true)] {
        EVALUATIONS.set(0);
        let decision = execute_batch::<FixedWindowAlgorithm, _>(
            &shards,
            &clock,
            None,
            &[available, first, occupied],
        )
        .unwrap();
        let BatchDecisionView::Denied { index, denial, .. } = decision.view() else {
            panic!("expected a batch denial");
        };
        assert_eq!(index, 1);
        assert_eq!(
            matches!(denial, Denial::StorageCapacity { .. }),
            capacity_denied
        );
        assert_eq!(EVALUATIONS.get(), 2);
    }
}
