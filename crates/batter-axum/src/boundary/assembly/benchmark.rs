use super::{Assembling, GuardedRouter, ProbePath, validate};
use crate::{RequestPolicy, ResponseConstructionBudget, RouteInventory};
use axum::{Router, routing::get};
use batter_core::lifecycle::ShutdownHandle;
use std::{
    hint::black_box,
    time::{Duration, Instant},
};

fn group(name: &'static str, count: usize) -> Assembling {
    let policy = RequestPolicy::new(
        ShutdownHandle::new_unapproved().operation_admission(),
        ResponseConstructionBudget::new(Duration::from_secs(1)).expect("positive budget"),
    );
    let paths: Vec<_> = (0..count)
        .map(|i| format!("/api/v1/{name}/section-{i}/{{id}}/details"))
        .collect();
    let router = paths.iter().fold(Router::new(), |router, path| {
        router.route(path, get(|| async {}))
    });
    let inventory = RouteInventory::new(paths).expect("distinct synthetic routes");
    Assembling::new(
        name,
        policy.into(),
        GuardedRouter::from_router(router, inventory),
    )
}

#[tokio::test]
#[ignore = "release microbenchmark"]
async fn benchmark_route_validation() {
    if cfg!(debug_assertions) {
        panic!("run benchmark_route_validation with --release");
    }
    let names = [
        "main", "files", "exports", "sync", "events", "updates", "sales", "admin",
    ];
    let probes = [ProbePath::new("/live").expect("static probe")];
    for (case, counts, repetitions) in [
        ("one router", &[100][..], 20),
        ("two small groups", &[4, 2][..], 200),
        ("one large and five small", &[390, 2, 1, 5, 1, 1][..], 3),
        ("eight equal groups", &[50; 8][..], 1),
    ] {
        let groups: Vec<_> = names
            .into_iter()
            .zip(counts)
            .map(|(name, &count)| group(name, count))
            .collect();
        let mut samples = Vec::new();
        for _ in 0..15 {
            let start = Instant::now();
            for _ in 0..repetitions {
                validate(black_box(&groups), &probes)
                    .await
                    .expect("disjoint route groups");
            }
            samples.push(start.elapsed() / repetitions);
        }
        samples.sort_unstable();
        println!("{case}: {:?} per validation (median of 15)", samples[7]);
    }
}
