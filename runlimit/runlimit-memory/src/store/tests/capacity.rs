use std::{
    sync::{
        Barrier,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};

use super::*;
use crate::PoisonedShardError;
use crate::test_support::{
    assert_concurrent_quota, bounded_cleanup_config, fill_and_expire, subjects_for_shard,
};

#[derive(Clone, Default)]
struct PanicOnceClock {
    panic_next: Arc<AtomicBool>,
}

impl PanicOnceClock {
    fn panic_once(&self) {
        self.panic_next.store(true, Ordering::Relaxed);
    }
}

impl Clock for PanicOnceClock {
    fn now(&self) -> Duration {
        assert!(
            !self.panic_next.swap(false, Ordering::Relaxed),
            "panic from test clock"
        );
        Duration::ZERO
    }
}

#[test]
fn capacity_exhaustion_does_not_evict_an_active_entry() {
    let store = with_clock(
        MemoryStoreConfig::new(1)
            .unwrap()
            .with_shard_count(1)
            .unwrap(),
        ManualClock::default(),
    );
    let policy = policy("auth.login", "client", 10, Duration::from_mins(1));

    assert!(
        store
            .check(&Check::new(subject(1).bind(&policy)))
            .unwrap()
            .permits_request()
    );
    let denied = store.check(&Check::new(subject(2).bind(&policy))).unwrap();
    assert_eq!(
        denied,
        Decision::denied(storage_capacity(Some(Duration::from_mins(1))))
    );
    assert_eq!(store.stats().unwrap().entries(), 1);
}

#[test]
fn default_configuration_can_use_its_entire_capacity() {
    let store = with_clock(MemoryStoreConfig::new(64).unwrap(), ManualClock::default());
    let policy = policy("auth.login", "client", 10, Duration::from_mins(1));

    for byte in 0..64 {
        assert!(
            store
                .check(&Check::new(subject(byte).bind(&policy)))
                .unwrap()
                .permits_request()
        );
    }

    let denied = store.check(&Check::new(subject(64).bind(&policy))).unwrap();
    assert!(!denied.permits_request());
    assert_eq!(store.stats().unwrap().entries(), 64);
}

#[test]
fn a_cross_shard_batch_preserves_input_order_and_updates_each_shard() {
    let store = with_clock(
        MemoryStoreConfig::new(4)
            .unwrap()
            .with_shard_count(2)
            .unwrap(),
        ManualClock::default(),
    );
    let policy = policy("auth.login", "client", 10, Duration::from_mins(1));
    let shard_zero = subjects_for_shard(&store.shell, &policy, 0, 1)[0];
    let shard_one = subjects_for_shard(&store.shell, &policy, 1, 2);
    let checks = [
        Check::new(shard_one[0].bind(&policy)).with_cost(2).unwrap(),
        Check::new(shard_zero.bind(&policy)).with_cost(3).unwrap(),
        Check::new(shard_one[1].bind(&policy)).with_cost(4).unwrap(),
    ];

    assert_eq!(
        store.check_all(&checks),
        Ok(BatchDecision::allowed(vec![
            allowance(10, 8, Duration::from_mins(1)),
            allowance(10, 7, Duration::from_mins(1)),
            allowance(10, 6, Duration::from_mins(1)),
        ])
        .unwrap())
    );
    assert_eq!(store.shell.shards().shard(0).lock().unwrap().used(), 1);
    assert_eq!(store.shell.shards().shard(1).lock().unwrap().used(), 2);
}

#[test]
fn a_full_shard_denies_a_batch_while_another_shard_has_room() {
    let store = with_clock(
        MemoryStoreConfig::new(6)
            .unwrap()
            .with_shard_count(2)
            .unwrap(),
        ManualClock::default(),
    );
    let policy = policy("auth.login", "client", 10, Duration::from_mins(1));
    let crowded = subjects_for_shard(&store.shell, &policy, 0, 4);
    let other = subjects_for_shard(&store.shell, &policy, 1, 1)[0];

    for key in &crowded[..2] {
        assert!(
            store
                .check(&Check::new((*key).bind(&policy)))
                .unwrap()
                .permits_request()
        );
    }
    let checks = [
        Check::new(other.bind(&policy)),
        Check::new(crowded[2].bind(&policy)),
        Check::new(crowded[3].bind(&policy)),
    ];

    assert_eq!(
        store.check_all(&checks),
        Ok(BatchDecision::denied(2, 3, storage_capacity(Some(Duration::from_mins(1)))).unwrap())
    );
    assert_eq!(store.shell.shards().shard(0).lock().unwrap().used(), 2);
    assert_eq!(store.shell.shards().shard(1).lock().unwrap().used(), 0);

    assert!(
        store
            .check(&Check::new(crowded[2].bind(&policy)))
            .unwrap()
            .permits_request()
    );
    assert!(
        store
            .check(&Check::new(other.bind(&policy)))
            .unwrap()
            .permits_request()
    );
}

#[test]
fn an_unsatisfiable_per_shard_batch_returns_a_structural_error() {
    let store = with_clock(
        MemoryStoreConfig::new(4)
            .unwrap()
            .with_shard_count(2)
            .unwrap(),
        ManualClock::default(),
    );
    let policy = policy("auth.login", "client", 2, Duration::from_mins(1));
    let keys = subjects_for_shard(&store.shell, &policy, 0, 3);
    let other = subjects_for_shard(&store.shell, &policy, 1, 1)[0];
    let other_check = Check::new(other.bind(&policy));
    assert_eq!(
        store.check(&other_check),
        Ok(Decision::allowed(allowance(2, 1, Duration::from_mins(1))))
    );
    let checks = [
        other_check,
        Check::new(keys[0].bind(&policy)),
        Check::new(keys[1].bind(&policy)),
        Check::new(keys[2].bind(&policy)),
    ];

    assert_eq!(
        store.check_all(&checks),
        Err(MemoryBatchError::BatchExceedsShardCapacity {
            shard_index: 0,
            key_count: 3,
            capacity: 2,
        })
    );
    assert_eq!(store.stats().unwrap().entries(), 1);
    assert_eq!(
        store.check(&other_check),
        Ok(Decision::allowed(allowance(2, 0, Duration::from_mins(1))))
    );
}

fn expired_store() -> (MemoryStore<ManualClock>, runlimit_core::FixedWindowPolicy) {
    let clock = ManualClock::default();
    let store = with_clock(bounded_cleanup_config(), clock.clone());
    let window = Duration::from_secs(1);
    let policy = policy("auth.login", "client", 10, window);
    fill_and_expire(&clock, window, |byte| {
        store
            .check(&Check::new(subject(byte).bind(&policy)))
            .unwrap()
    });
    (store, policy)
}

#[test]
fn expiry_cleanup_is_bounded_and_capacity_remains_hard_bounded() {
    let (store, policy) = expired_store();
    for byte in [4, 5] {
        assert!(
            store
                .check(&Check::new(subject(byte).bind(&policy)))
                .unwrap()
                .permits_request()
        );
        assert_eq!(store.stats().unwrap().entries(), 3);
    }
}

#[test]
fn a_cross_shard_batch_attributes_cleanup_to_each_checks_target() {
    let clock = ManualClock::default();
    let store = with_clock(
        MemoryStoreConfig::new(8)
            .unwrap()
            .with_shard_count(2)
            .unwrap()
            .with_max_expired_removals_per_check(1)
            .unwrap(),
        clock.clone(),
    );
    let policy = policy("auth.login", "client", 10, Duration::from_secs(1));
    let shard_zero = subjects_for_shard(&store.shell, &policy, 0, 6);
    let shard_one = subjects_for_shard(&store.shell, &policy, 1, 5);

    for key in shard_zero[..4].iter().chain(&shard_one[..4]) {
        assert!(
            store
                .check(&Check::new((*key).bind(&policy)))
                .unwrap()
                .permits_request()
        );
    }
    clock.advance(Duration::from_secs(1));

    let checks = [
        Check::new(shard_zero[4].bind(&policy)),
        Check::new(shard_one[4].bind(&policy)),
        Check::new(shard_zero[5].bind(&policy)),
    ];
    let cleanup_batch = store.check_all(&checks).unwrap();
    assert!(
        matches!(
            cleanup_batch.view(),
            BatchDecisionView::Allowed { allowances } if allowances.len() == 3
        ),
        "the two checks targeting shard 0 need two cleanup slots: {cleanup_batch:?}"
    );

    let shard = store.shell.shards().shard(0).lock().unwrap();
    assert_eq!(shard.used(), 4);
    assert_eq!(shard.expiration_count_at_or_before(1_000), 2);
    drop(shard);

    let shard = store.shell.shards().shard(1).lock().unwrap();
    assert_eq!(shard.used(), 4);
    assert_eq!(shard.expiration_count_at_or_before(1_000), 3);
}

#[test]
fn an_atomic_batch_receives_the_cleanup_budget_for_each_check() {
    let (store, policy) = expired_store();
    let checks = [4, 5, 6].map(|byte| Check::new(subject(byte).bind(&policy)));
    let result = store.check_all(&checks).unwrap();
    assert!(matches!(
        result.view(),
        BatchDecisionView::Allowed { allowances } if allowances.len() == 3
    ));
    assert_eq!(store.stats().unwrap().entries(), 3);
}

#[test]
fn auxiliary_expiry_index_remains_bounded_across_many_windows() {
    let clock = ManualClock::default();
    let store = with_clock(
        MemoryStoreConfig::new(1)
            .unwrap()
            .with_shard_count(1)
            .unwrap(),
        clock.clone(),
    );
    let policy = policy("auth.login", "client", 1, Duration::from_millis(1));
    let check = Check::new(subject(1).bind(&policy));

    for _ in 0..1_000 {
        assert!(store.check(&check).unwrap().permits_request());
        clock.advance(Duration::from_millis(1));
    }

    let shard = store.shell.shards().shard(0).lock().unwrap();
    assert_eq!(shard.used(), 1);
    assert_eq!(shard.expiration_count(), 1);
}

#[test]
fn targeted_expired_refresh_keeps_indexes_aligned_for_single_and_batch() {
    for use_batch in [false, true] {
        let clock = ManualClock::default();
        let store = with_clock(
            MemoryStoreConfig::new(2)
                .unwrap()
                .with_shard_count(1)
                .unwrap()
                .with_max_expired_removals_per_check(1)
                .unwrap(),
            clock.clone(),
        );
        let policy = policy("auth.login", "client", 10, Duration::from_millis(2));
        let earlier = Check::new(subject(1).bind(&policy));
        let target = Check::new(subject(2).bind(&policy));

        assert!(store.check(&earlier).unwrap().permits_request());
        clock.advance(Duration::from_millis(1));
        assert!(store.check(&target).unwrap().permits_request());
        clock.advance(Duration::from_millis(2));

        let decision = if use_batch {
            single_decision(&store.check_all(std::slice::from_ref(&target)).unwrap())
        } else {
            store.check(&target).unwrap()
        };
        assert_eq!(
            decision,
            Decision::allowed(allowance(10, 9, Duration::from_millis(2)))
        );

        let key = target.counter_key();
        let shard = store.shell.shards().shard(0).lock().unwrap();
        assert_eq!(shard.used(), 1);
        assert_eq!(shard.expiration_count(), 1);
        assert_eq!(shard.entry(key), Some((&Entry { used: 1 }, 5)));
        assert!(shard.contains_expiration(key, 5));
    }
}

#[test]
fn a_denied_batch_does_not_consume_other_checks() {
    let store = with_clock(
        MemoryStoreConfig::new(8)
            .unwrap()
            .with_shard_count(1)
            .unwrap(),
        ManualClock::default(),
    );
    let exhausted = policy("auth.login", "client", 1, Duration::from_mins(1));
    let untouched = policy("auth.login", "identity", 1, Duration::from_mins(1));
    let exhausted_check = Check::new(subject(1).bind(&exhausted));
    let untouched_check = Check::new(subject(2).bind(&untouched));

    assert!(store.check(&exhausted_check).unwrap().permits_request());
    let result = store
        .check_all(&[exhausted_check, untouched_check])
        .unwrap();
    assert!(matches!(
        result.view(),
        BatchDecisionView::Denied {
            index: 0,
            batch_size,
            ..
        } if batch_size.get() == 2
    ));

    assert!(
        store
            .check(&Check::new(subject(2).bind(&untouched)))
            .unwrap()
            .permits_request()
    );
}

#[test]
fn duplicate_keys_are_rejected_before_consumption() {
    let store = with_clock(MemoryStoreConfig::new(8).unwrap(), ManualClock::default());
    let alpha = policy("auth.alpha", "client", 2, Duration::from_mins(1));
    let beta = policy("auth.beta", "client", 2, Duration::from_mins(1));
    let checks = [
        Check::new(subject(1).bind(&beta)),
        Check::new(subject(1).bind(&beta)),
        Check::new(subject(2).bind(&alpha)),
        Check::new(subject(2).bind(&alpha)),
    ];

    assert_eq!(
        store.check_all(&checks),
        Err(MemoryBatchError::InvalidBatch(BatchError::DuplicateKey {
            first_index: 0,
            duplicate_index: 1,
        }))
    );
    assert_eq!(store.stats().unwrap().entries(), 0);
}

#[test]
fn concurrent_checks_never_over_admit() {
    let store = with_clock(MemoryStoreConfig::new(8).unwrap(), ManualClock::default());
    let policy = policy("auth.login", "client", 25, Duration::from_mins(1));
    let check = Check::new(subject(1).bind(&policy));
    assert_concurrent_quota(100, 25, || store.check(&check).unwrap());
    assert_eq!(store.stats().unwrap().entries(), 1);
}

#[test]
fn concurrent_cross_shard_batches_lock_consistently_and_never_over_admit() {
    const THREAD_COUNT: usize = 8;
    const CALLS_PER_THREAD: usize = 64;

    let store = with_clock(
        MemoryStoreConfig::new(2)
            .unwrap()
            .with_shard_count(2)
            .unwrap(),
        ManualClock::default(),
    );
    let limit = u64::try_from(THREAD_COUNT * CALLS_PER_THREAD).unwrap();
    let policy = policy("auth.login", "client", limit, Duration::from_mins(1));
    let first = subjects_for_shard(&store.shell, &policy, 0, 1)[0];
    let second = subjects_for_shard(&store.shell, &policy, 1, 1)[0];
    let store = Arc::new(store);
    let policy = Arc::new(policy);
    let barrier = Arc::new(Barrier::new(THREAD_COUNT));
    let (finished_sender, finished_receiver) = mpsc::channel();

    let threads = (0..THREAD_COUNT)
        .map(|thread_index| {
            let store = Arc::clone(&store);
            let policy = Arc::clone(&policy);
            let barrier = Arc::clone(&barrier);
            let finished_sender = finished_sender.clone();
            thread::spawn(move || {
                for call_index in 0..CALLS_PER_THREAD {
                    barrier.wait();
                    let subjects = if (thread_index + call_index) % 2 == 0 {
                        [first, second]
                    } else {
                        [second, first]
                    };
                    let checks = subjects.map(|subject| Check::new(subject.bind(policy.as_ref())));
                    let result = store.check_all(&checks).unwrap();
                    assert!(
                        matches!(
                            result.view(),
                            BatchDecisionView::Allowed { allowances }
                                if allowances.len() == checks.len()
                        ),
                        "every call through the configured limit must be allowed: {result:?}"
                    );
                }
                finished_sender.send(()).unwrap();
            })
        })
        .collect::<Vec<_>>();
    drop(finished_sender);

    for _ in 0..THREAD_COUNT {
        finished_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("cross-shard batches must not deadlock");
    }
    for thread in threads {
        thread.join().unwrap();
    }

    assert_eq!(store.stats().unwrap().entries(), 2);
    for key in [first, second] {
        assert_eq!(
            store.check(&Check::new(key.bind(policy.as_ref()))),
            Ok(Decision::denied(quota(limit, Duration::from_mins(1))))
        );
    }
}

#[test]
fn a_poisoned_default_shard_remains_fail_closed() {
    let clock = PanicOnceClock::default();
    let store = with_clock(
        MemoryStoreConfig::new(1)
            .unwrap()
            .with_shard_count(1)
            .unwrap(),
        clock.clone(),
    );
    let policy = policy("auth.login", "client", 1, Duration::from_mins(1));
    let exhausted = Check::new(subject(1).bind(&policy));
    let new_key = Check::new(subject(2).bind(&policy));

    assert!(store.check(&exhausted).unwrap().permits_request());
    clock.panic_once();
    let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = store.check(&new_key);
    }));
    assert!(panic_result.is_err());

    let poisoned = Err(PoisonedShardError { shard_index: 0 });
    assert_eq!(store.check(&exhausted), poisoned);
    assert_eq!(store.check(&new_key), poisoned);
    assert_eq!(store.check(&exhausted), poisoned);
    assert_eq!(store.stats(), Err(PoisonedShardError { shard_index: 0 }));
    assert_eq!(store.clear(), Err(PoisonedShardError { shard_index: 0 }));
}

#[test]
fn batch_preflight_preserves_validation_capacity_and_lock_precedence() {
    let clock = PanicOnceClock::default();
    let store = with_clock(
        MemoryStoreConfig::new(1)
            .unwrap()
            .with_shard_count(1)
            .unwrap()
            .with_max_batch_size(2)
            .unwrap(),
        clock.clone(),
    );
    let policy = policy("auth.preflight", "client", 1, Duration::from_mins(1));
    let checks = [
        Check::new(subject(1).bind(&policy)),
        Check::new(subject(2).bind(&policy)),
        Check::new(subject(3).bind(&policy)),
    ];

    clock.panic_once();
    let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = store.check(&checks[0]);
    }));
    assert!(panic_result.is_err());

    assert_eq!(
        store.check_all(&[]),
        Err(MemoryBatchError::InvalidBatch(BatchError::EmptyBatch))
    );
    assert_eq!(
        store.check_all(&[checks[0], checks[0]]),
        Err(MemoryBatchError::InvalidBatch(BatchError::DuplicateKey {
            first_index: 0,
            duplicate_index: 1,
        }))
    );
    assert_eq!(
        store.check_all(&checks),
        Err(MemoryBatchError::InvalidBatch(BatchError::BatchTooLarge {
            actual: 3,
            maximum: 2,
        }))
    );
    assert_eq!(
        store.check_all(&checks[..2]),
        Err(MemoryBatchError::BatchExceedsShardCapacity {
            shard_index: 0,
            key_count: 2,
            capacity: 1,
        })
    );
    assert_eq!(
        store.check_all(&checks[..1]),
        Err(MemoryBatchError::PoisonedShard(PoisonedShardError {
            shard_index: 0
        }))
    );
}

#[test]
fn failed_checks_and_one_check_batches_keep_policy_metadata() {
    let clock = PanicOnceClock::default();
    let observer = Arc::new(RecordingObserver::default());
    let store = with_clock(
        MemoryStoreConfig::new(1)
            .unwrap()
            .with_shard_count(1)
            .unwrap(),
        clock.clone(),
    )
    .with_observer(observer.clone());
    let policy = policy("auth.observed-failure", "client", 1, Duration::from_mins(1));
    let check = Check::new(subject(1).bind(&policy));

    clock.panic_once();
    let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = store.check(&check);
    }));
    assert!(panic_result.is_err());
    assert_eq!(
        store.check(&check),
        Err(PoisonedShardError { shard_index: 0 })
    );
    assert_eq!(
        store.check_all(&[check]),
        Err(MemoryBatchError::PoisonedShard(PoisonedShardError {
            shard_index: 0
        }))
    );

    observer.assert_failed_check_and_batch();
}

#[test]
fn explicit_recovery_resets_only_poisoned_shards_behind_an_arc() {
    let clock = PanicOnceClock::default();
    let store = Arc::new(with_clock(
        MemoryStoreConfig::new(4)
            .unwrap()
            .with_shard_count(2)
            .unwrap(),
        clock.clone(),
    ));
    let policy = policy("auth.login", "client", 1, Duration::from_mins(1));
    let reset_subject = subjects_for_shard(&store.shell, &policy, 0, 1)[0];
    let retained_subject = subjects_for_shard(&store.shell, &policy, 1, 1)[0];
    let reset_check = Check::new(reset_subject.bind(&policy));
    let retained_check = Check::new(retained_subject.bind(&policy));

    assert!(store.check(&reset_check).unwrap().permits_request());
    assert!(store.check(&retained_check).unwrap().permits_request());
    clock.panic_once();
    let panicked_store = Arc::clone(&store);
    let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _ = panicked_store.check(&reset_check);
    }));
    assert!(panic_result.is_err());

    assert_eq!(
        store.check(&reset_check),
        Err(PoisonedShardError { shard_index: 0 })
    );
    assert!(!store.check(&retained_check).unwrap().permits_request());
    assert!(format!("{store:?}").contains("poisoned_shards: 1"));

    assert_eq!(store.recover_poisoned(), 1);
    assert_eq!(
        store.recover_poisoned(),
        0,
        "recovery must be idempotent when no new panic occurs"
    );
    assert_eq!(store.stats().unwrap().entries(), 1);
    assert!(
        store.check(&reset_check).unwrap().permits_request(),
        "the recovered shard starts with empty quota state"
    );
    assert!(
        !store.check(&retained_check).unwrap().permits_request(),
        "healthy-shard quota state must survive recovery"
    );
    assert!(format!("{store:?}").contains("poisoned_shards: 0"));
}

#[test]
fn recovery_reopens_every_shard_poisoned_by_an_unwinding_batch() {
    let clock = PanicOnceClock::default();
    let store = Arc::new(with_clock(
        MemoryStoreConfig::new(2)
            .unwrap()
            .with_shard_count(2)
            .unwrap(),
        clock.clone(),
    ));
    let policy = policy("auth.login", "client", 1, Duration::from_mins(1));
    let shard_zero = subjects_for_shard(&store.shell, &policy, 0, 1)[0];
    let shard_one = subjects_for_shard(&store.shell, &policy, 1, 1)[0];
    let checks = [
        Check::new(shard_one.bind(&policy)),
        Check::new(shard_zero.bind(&policy)),
    ];

    clock.panic_once();
    let panicked_store = Arc::clone(&store);
    let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _ = panicked_store.check_all(&checks);
    }));
    assert!(panic_result.is_err());
    assert_eq!(
        store.check(&checks[0]),
        Err(PoisonedShardError { shard_index: 1 })
    );
    assert_eq!(
        store.check(&checks[1]),
        Err(PoisonedShardError { shard_index: 0 })
    );

    assert_eq!(store.recover_poisoned(), 2);
    assert_eq!(store.stats().unwrap().entries(), 0);
    let recovered = store.check_all(&checks).unwrap();
    assert!(
        matches!(
            recovered.view(),
            BatchDecisionView::Allowed { allowances } if allowances.len() == 2
        ),
        "all shards must be usable after one atomic recovery: {recovered:?}"
    );
}
