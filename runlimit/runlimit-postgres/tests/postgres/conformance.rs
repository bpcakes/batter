use super::*;
use runlimit_memory::{Clock, MemoryStore, MemoryStoreConfig};
use support::decisions::{allowance, quota};

fn shape(decision: &Decision) -> String {
    match decision.view() {
        DecisionView::Allowed { allowance } => format!(
            "allowed {} of {}",
            allowance.available(),
            allowance.capacity()
        ),
        DecisionView::Denied {
            denial: Denial::QuotaExceeded(quota),
        } => format!("quota denied at {}", quota.capacity()),
        DecisionView::Denied {
            denial: Denial::StorageCapacity { .. },
        } => "capacity denied".to_owned(),
        DecisionView::ShadowDenied { denial } => format!("shadow denied at {}", denial.capacity()),
    }
}

#[derive(Clone, Default)]
struct ConformanceClock {
    now_millis: Arc<AtomicU64>,
}

impl ConformanceClock {
    fn set(&self, now_millis: u64) {
        self.now_millis.store(now_millis, Ordering::Relaxed);
    }
}

impl Clock for ConformanceClock {
    fn now(&self) -> Duration {
        Duration::from_millis(self.now_millis.load(Ordering::Relaxed))
    }
}

#[derive(Clone, Copy, Debug)]
struct TransitionStep {
    name: &'static str,
    at_millis: u64,
    cost: u64,
    expected: Decision,
}

fn fixed_window_transitions() -> [TransitionStep; 6] {
    [
        TransitionStep {
            name: "new window",
            at_millis: 0,
            cost: 2,
            expected: Decision::allowed(allowance(5, 3, Duration::from_secs(10))),
        },
        TransitionStep {
            name: "live increment",
            at_millis: 3_000,
            cost: 2,
            expected: Decision::allowed(allowance(5, 1, Duration::from_secs(7))),
        },
        TransitionStep {
            name: "live denial",
            at_millis: 3_000,
            cost: 2,
            expected: Decision::denied(quota(5, Duration::from_secs(7))),
        },
        TransitionStep {
            name: "exact fill after denial",
            at_millis: 9_000,
            cost: 1,
            expected: Decision::allowed(allowance(5, 0, Duration::from_secs(1))),
        },
        TransitionStep {
            name: "full-window denial",
            at_millis: 9_000,
            cost: 1,
            expected: Decision::denied(quota(5, Duration::from_secs(1))),
        },
        TransitionStep {
            name: "exact-expiry renewal",
            at_millis: 10_000,
            cost: 3,
            expected: Decision::allowed(allowance(5, 2, Duration::from_secs(10))),
        },
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn memory_and_postgres_share_fixed_window_transition_semantics() {
    let postgres_pool = test_pool(2).await;
    let postgres = test_limiter(postgres_pool.clone());
    let memory_clock = ConformanceClock::default();
    let memory =
        MemoryStore::builder(MemoryStoreConfig::new(1).expect("test memory capacity is valid"))
            .with_clock(memory_clock.clone())
            .build();
    let policy = unique_policy("fixed-window-conformance", 5, Duration::from_secs(10));
    let subject = key(11);

    let observations = async {
        let transitions = fixed_window_transitions();
        let mut observations = Vec::with_capacity(transitions.len());
        for step in transitions {
            memory_clock.set(step.at_millis);
            if step.at_millis == 10_000 {
                sqlx::query(
                    r"
UPDATE runlimit_fixed_windows
SET window_expires_at = pg_catalog.clock_timestamp()
WHERE
    config_fingerprint = $1
    AND subject_key = $2
",
                )
                .bind(policy.fingerprint().as_bytes().as_slice())
                .bind(subject.as_bytes().as_slice())
                .execute(&postgres_pool)
                .await?;
            }

            let check = Check::new(subject.bind(&policy)).with_cost(step.cost)?;
            let memory_decision = memory.check(&check)?;
            let postgres_decision = postgres.check(&check).await?;
            observations.push((step, memory_decision, postgres_decision));
        }
        Ok::<_, Box<dyn std::error::Error>>(observations)
    }
    .await;

    let deleted_rows = delete_counter(&postgres_pool, &policy, subject).await;
    drop(postgres);
    postgres_pool.close().await;

    let observations = observations.expect("both backends replay the transition sequence");
    for (step, memory_decision, postgres_decision) in observations {
        assert_eq!(
            memory_decision.permits_request(),
            postgres_decision.permits_request(),
            "backends disagreed on admission at the '{}' transition",
            step.name
        );
        assert_eq!(
            shape(&memory_decision),
            shape(&postgres_decision),
            "backends disagreed on the outcome at the '{}' transition",
            step.name
        );
        assert_eq!(
            memory_decision, step.expected,
            "memory returned the wrong '{}' transition",
            step.name
        );
        let postgres_duration = match postgres_decision.view() {
            DecisionView::Allowed { allowance } => allowance.replenishes_after().duration(),
            DecisionView::Denied {
                denial: Denial::QuotaExceeded(quota),
            }
            | DecisionView::ShadowDenied { denial: quota } => quota.retry_after().duration(),
            DecisionView::Denied {
                denial: Denial::StorageCapacity { .. },
            } => panic!("the transition sequence never exhausts storage capacity"),
        };
        assert!(
            postgres_duration <= policy.window().duration(),
            "PostgreSQL returned an overlong duration at the '{}' transition",
            step.name
        );
    }
    assert_eq!(deleted_rows, 1);
}
