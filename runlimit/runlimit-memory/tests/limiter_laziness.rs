//! The async trait must defer consumption until its future is polled.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use runlimit_core::{
    Check, FixedWindowPolicy, GcraPolicy, Limiter, Observer, PolicyId, ScopeId, SubjectKey,
};
use runlimit_memory::{Clock, GcraStore, MemoryStore, MemoryStoreConfig};

#[path = "support/quota.rs"]
mod quota;
use quota::{consume_last_allowance, poll_ready};

struct FrozenClock(Arc<AtomicUsize>);

struct PanickingObserver;

impl Observer for PanickingObserver {
    fn observe(&self, _: &runlimit_core::Observation<'_>) {
        panic!("observer failure");
    }
}

impl Clock for FrozenClock {
    fn now(&self) -> Duration {
        self.0.fetch_add(1, Ordering::Relaxed);
        Duration::ZERO
    }
}

fn assert_lazy<L: Limiter>(
    limiter: &L,
    check: &Check<'_, L::Policy>,
    batch: bool,
    clock_reads: &AtomicUsize,
) {
    let checks = std::slice::from_ref(check);
    if batch {
        drop(limiter.check_all(checks));
    } else {
        drop(limiter.check(check));
    }

    assert_eq!(clock_reads.load(Ordering::Relaxed), 0);
    assert!(poll_ready(limiter.check_all(&[])).is_err());
    assert_eq!(clock_reads.load(Ordering::Relaxed), 0);

    consume_last_allowance(limiter, check, batch);
    assert_eq!(clock_reads.load(Ordering::Relaxed), 1);
    assert!(!poll_ready(limiter.check(check)).unwrap().permits_request());
    assert_eq!(clock_reads.load(Ordering::Relaxed), 2);
}

fn exercise_lazy_checks<L: Limiter>(
    batch: bool,
    policy: &L::Policy,
    build: impl Fn(MemoryStoreConfig, FrozenClock) -> L,
    with_observer: fn(L, Arc<dyn Observer>) -> L,
) {
    let check = Check::new(SubjectKey::from_digest([1; 32]).bind(policy));
    for observed in [false, true] {
        let reads = Arc::new(AtomicUsize::new(0));
        let mut store = build(
            MemoryStoreConfig::new(1).unwrap(),
            FrozenClock(Arc::clone(&reads)),
        );
        if observed {
            store = with_observer(store, Arc::new(PanickingObserver));
        }
        assert_lazy(&store, &check, batch, &reads);
    }
}

fn fixed_window(batch: bool) {
    let policy = FixedWindowPolicy::new(
        PolicyId::new("lazy").unwrap(),
        ScopeId::new("client").unwrap(),
        1,
        Duration::from_secs(60),
    )
    .unwrap();
    exercise_lazy_checks(
        batch,
        &policy,
        |config, clock| MemoryStore::builder(config).with_clock(clock).build(),
        MemoryStore::with_observer,
    );
}

fn gcra(batch: bool) {
    let policy = GcraPolicy::new(
        PolicyId::new("lazy").unwrap(),
        ScopeId::new("client").unwrap(),
        1,
        Duration::from_secs(60),
        1,
    )
    .unwrap();
    exercise_lazy_checks(
        batch,
        &policy,
        |config, clock| GcraStore::builder(config).with_clock(clock).build(),
        GcraStore::with_observer,
    );
}

#[test]
fn fixed_window_single_consumes_only_when_polled() {
    fixed_window(false);
}

#[test]
fn fixed_window_batch_consumes_only_when_polled() {
    fixed_window(true);
}

#[test]
fn gcra_single_consumes_only_when_polled() {
    gcra(false);
}

#[test]
fn gcra_batch_consumes_only_when_polled() {
    gcra(true);
}
