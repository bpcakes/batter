use super::*;
use runlimit_core::{Capacity, Delay, QuotaDenial};
use runlimit_memory::{MemoryStore, MemoryStoreConfig};
use std::num::NonZeroUsize;

#[tokio::test]
async fn storage_denial_without_retry_delay_preserves_batch_index_without_running_work() {
    let backend = Backend::new(Mode::Return(
        BatchDecision::denied(1, 2, Denial::StorageCapacity { retry_after: None }).unwrap(),
    ));
    let quota = Quota::new(backend);
    let first = policy("owner", 1);
    let second = policy("peer", 1);
    let checks = [
        Check::new(subject(1).bind(&first)),
        Check::new(subject(2).bind(&second)),
    ];
    let calls = AtomicUsize::new(0);
    let result = quota
        .run(&context(100), Checks::new(&checks).unwrap(), |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok::<_, Infallible>(()) }
        })
        .await;
    assert!(matches!(
        result,
        RunResult::StorageCapacity {
            index: 1,
            batch_size,
            retry_after: None,
        } if batch_size.get() == 2
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn memory_store_storage_capacity_blocks_enforce_and_shadow_atomically() {
    for mode in [QuotaMode::Enforce, QuotaMode::Shadow] {
        let store = MemoryStore::new(
            MemoryStoreConfig::new(2)
                .unwrap()
                .with_shard_count(1)
                .unwrap(),
        );
        let quota = Quota::new(store);
        let first = policy("owner", 2).with_quota_mode(mode);
        let second = policy("peer", 2).with_quota_mode(mode);
        let seed_first = [Check::new(subject(1).bind(&first))];
        let seed_filler = [Check::new(subject(3).bind(&first))];
        for seed in [&seed_first, &seed_filler] {
            assert!(matches!(
                quota
                    .run(&context(100), Checks::new(seed).unwrap(), |_| async {
                        Ok::<_, Infallible>(())
                    })
                    .await,
                RunResult::Admitted { work: Ok(()), .. }
            ));
        }

        let both = [
            Check::new(subject(1).bind(&first)),
            Check::new(subject(2).bind(&second)),
        ];
        let calls = AtomicUsize::new(0);
        let result = quota
            .run(&context(100), Checks::new(&both).unwrap(), |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Ok::<_, Infallible>(()) }
            })
            .await;
        assert!(matches!(
            result,
            RunResult::StorageCapacity {
                index: 1,
                batch_size,
                retry_after: Some(_),
            } if batch_size.get() == 2
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let follow_up = quota
            .run(
                &context(100),
                Checks::new(&seed_first).unwrap(),
                |_| async { Ok::<_, Infallible>(()) },
            )
            .await;
        assert!(matches!(
            follow_up,
            RunResult::Admitted {
                admission: Admission::Allowed { .. },
                work: Ok(()),
            }
        ));
    }
}

#[test]
fn run_result_debug_redacts_application_and_backend_payloads_without_debug_bounds() {
    struct NoDebug(&'static str);

    let batch_size = NonZeroUsize::new(2).unwrap();
    let denial = QuotaDenial::new(Capacity::new(5).unwrap(), Duration::from_secs(7));
    let samples: [RunResult<&'static str, &'static str, &'static str>; 7] = [
        RunResult::Rejected {
            index: 1,
            batch_size,
            denial,
        },
        RunResult::StorageCapacity {
            index: 1,
            batch_size,
            retry_after: Some(Delay::new(Duration::from_secs(3))),
        },
        RunResult::Backend {
            error: "secret-backend-marker",
            consumption: ConsumptionStatus::PossiblyConsumed,
        },
        RunResult::Interrupted {
            reason: Interruption::DeadlineExceeded,
            check: InterruptedCheck::InFlight,
        },
        RunResult::Admitted {
            admission: Admission::ShadowDenied {
                index: 0,
                batch_size,
                denial,
            },
            work: Ok("secret-output-marker"),
        },
        RunResult::Admitted {
            admission: Admission::ShadowDenied {
                index: 0,
                batch_size,
                denial,
            },
            work: Err(OperationError::Failed("secret-error-marker")),
        },
        RunResult::Admitted {
            admission: Admission::ShadowDenied {
                index: 0,
                batch_size,
                denial,
            },
            work: Err(OperationError::Interrupted(Interruption::Cancelled)),
        },
    ];
    for sample in &samples {
        let formatted = format!("{sample:?}");
        assert!(!formatted.contains("secret-backend-marker"), "{formatted}");
        assert!(!formatted.contains("secret-output-marker"), "{formatted}");
        assert!(!formatted.contains("secret-error-marker"), "{formatted}");
    }
    assert!(format!("{:?}", samples[1]).contains("RunResult::StorageCapacity"));
    assert!(format!("{:?}", samples[2]).contains("PossiblyConsumed"));
    assert!(format!("{:?}", samples[6]).contains("Err(Interrupted(Cancelled))"));

    let unformatted: RunResult<NoDebug, NoDebug, NoDebug> = RunResult::Backend {
        error: NoDebug("secret-non-debug"),
        consumption: ConsumptionStatus::NotConsumed,
    };
    let text = format!("{unformatted:?}");
    assert!(text.contains("RunResult::Backend"));
    assert!(text.contains("NotConsumed"));
    assert!(!text.contains("secret-non-debug"));
    let RunResult::Backend {
        error: NoDebug(raw),
        ..
    } = unformatted
    else {
        panic!("expected backend variant");
    };
    assert_eq!(raw, "secret-non-debug");
}
