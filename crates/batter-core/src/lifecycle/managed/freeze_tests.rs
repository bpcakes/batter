use super::*;
use crate::lifecycle::{
    LifecycleCoordinator,
    state::{Shared, Supervision},
};
use std::{num::NonZeroU64, sync::Arc};
use tokio::sync::watch;

struct Earlier(Instant);

impl ManagedSettlement for Earlier {
    fn disposition(&self) -> ManagedDisposition {
        ManagedDisposition::CleanupPermittedAfterEarlierInterruptions {
            count: NonZeroU64::MIN,
            latest_at: self.0,
        }
    }
}

#[tokio::test(start_paused = true)]
async fn clock_tightened_between_outcome_captures_applies_to_every_frozen_record() {
    let shared = Arc::new(Shared::new(Supervision::Driven(Duration::from_secs(1))));
    let earlier = Instant::now();
    tokio::time::advance(Duration::from_secs(1)).await;
    shared.request();
    let finished = ManagedOutcome {
        initialization: ManagedInitialization::Initialized,
        settlement: Some(SettlementEvidence::new(Earlier(earlier))),
        finished: true,
        ..ManagedOutcome::default()
    };
    let (_, first) = watch::channel(finished.clone());
    let (publish_peer, second) = watch::channel(ManagedOutcome::default());
    let observers = [("worker", first), ("peer", second)]
        .into_iter()
        .map(|(name, completion)| {
            if name == "peer" {
                shared.request_since(earlier);
                drop(publish_peer.send_replace(finished.clone()));
            }
            (
                name,
                ManagedObserver {
                    completion,
                    shared: shared.clone(),
                },
            )
        });

    let records = freeze_records(
        observers,
        &LifecycleCoordinator {
            shared: shared.clone(),
        },
    );
    assert_eq!(records.len(), 2);
    for record in records {
        assert!(record.outcome.finished);
        assert_eq!(
            record.outcome.settlement.unwrap().disposition(),
            ManagedDisposition::Unsettled
        );
    }
}
