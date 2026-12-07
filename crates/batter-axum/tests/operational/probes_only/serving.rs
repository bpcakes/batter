//! Real-TCP serving of a probes-only worker health server via `Startup::protected`.

use super::{LeaseObservers, SECOND, worker_health_boundary};
use batter_core::{
    cleanup::CleanupBudget,
    lifecycle::{Readiness, ShutdownBudget, Supervisor},
    operation::OperationOwner,
    startup::{ApplicationError, Startup},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

async fn http_get(address: std::net::SocketAddr, path: &str) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let raw = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(raw.as_bytes()).await.unwrap();
    let mut response = String::new();
    timeout(Duration::from_secs(2), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    response
}

#[tokio::test]
async fn probe_boundary_serves_over_real_tcp_through_protected_startup_and_drains_cleanly() {
    let cleanup = CleanupBudget::new(SECOND, SECOND, SECOND).unwrap();
    let supervisor = Supervisor::new(ShutdownBudget::new(SECOND, SECOND, SECOND, cleanup).unwrap());
    let control = supervisor.handle();
    let leases = LeaseObservers::default();
    let (startup_leases, startup_status) = (leases.clone(), control.status());
    let cleaned = Arc::new(AtomicBool::new(false));
    let cleanup_flag = cleaned.clone();

    let starting = Startup::protected(
        supervisor,
        OperationOwner::new(Duration::from_secs(5))
            .unwrap()
            .into_context(),
        cleanup,
        async move |scope| {
            scope.stage("health.bind")?;
            scope
                .reserve_cleanup("worker-leases")?
                .register(move || async move {
                    cleanup_flag.store(true, Ordering::SeqCst);
                    Ok(())
                });
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            worker_health_boundary(startup_status, &startup_leases).register_in(
                scope,
                "worker-health",
                listener,
            )?;
            Ok::<_, ApplicationError>(address)
        },
    )
    .without_readiness_approval()
    .start();

    let (unapproved, address) = timeout(Duration::from_secs(3), starting.finish_with_output())
        .await
        .unwrap()
        .unwrap();

    for (path, status, expected_fragment) in [
        (
            "/health/ready",
            "HTTP/1.1 503 ",
            "referrer-policy: no-referrer\r\n",
        ),
        (
            "/health/capabilities",
            "HTTP/1.1 200 ",
            r#""lifecycle":"starting""#,
        ),
        (
            "/missing",
            "HTTP/1.1 404 ",
            "referrer-policy: no-referrer\r\n",
        ),
    ] {
        let response = http_get(address, path).await;
        assert!(response.starts_with(status), "{path}: {response}");
        assert!(response.contains(expected_fragment), "{path}: {response}");
        assert!(response.contains("x-request-id: "), "{path}: {response}");
    }

    let running = unapproved.approve_readiness();
    timeout(SECOND, control.status().wait_ready())
        .await
        .unwrap()
        .unwrap();

    let ready_unleased = http_get(address, "/health/ready").await;
    assert!(
        ready_unleased.starts_with("HTTP/1.1 503 "),
        "{ready_unleased}"
    );

    leases.signing.store(true, Ordering::Release);
    leases.encryption.store(true, Ordering::Release);
    let ready_ok = http_get(address, "/health/ready").await;
    assert!(ready_ok.starts_with("HTTP/1.1 200 "), "{ready_ok}");

    let caps_ready = http_get(address, "/health/capabilities").await;
    assert!(caps_ready.starts_with("HTTP/1.1 200 "), "{caps_ready}");
    assert!(
        caps_ready.contains(r#""lifecycle":"ready","signing_lease":true,"encryption_lease":true"#),
        "{caps_ready}"
    );

    control.request();
    timeout(Duration::from_secs(2), running.wait_checked())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(control.status().readiness(), Readiness::Stopped);
    assert!(cleaned.load(Ordering::SeqCst));
    assert!(TcpStream::connect(address).await.is_err());
}
