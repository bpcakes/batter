use std::{io::ErrorKind, net::TcpListener, process::Command};

pub fn assert_refused(test: &str, url_variable: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind decoy listener");
    let port = listener.local_addr().expect("listener address").port();
    listener
        .set_nonblocking(true)
        .expect("configure nonblocking listener");
    let output = Command::new(std::env::current_exe().expect("test binary"))
        .args(["--ignored", "--exact", test])
        .env(
            url_variable,
            format!("postgresql://fixture@127.0.0.2:{port}/runlimit_test"),
        )
        .env("PGHOSTADDR", "127.0.0.1")
        .output()
        .expect("launch PGHOSTADDR refusal probe");
    assert!(
        !output.status.success(),
        "live test must fail when PGHOSTADDR is exported"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("unset PGHOSTADDR"),
        "expected PGHOSTADDR refusal, got:\n{combined}"
    );
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock),
        "live fixture must refuse PGHOSTADDR before opening any pool"
    );
}
