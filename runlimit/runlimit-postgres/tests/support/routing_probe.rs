use std::{
    ffi::OsString, io::ErrorKind, net::TcpListener, os::unix::ffi::OsStringExt, process::Command,
};

pub fn assert_refused(test: &str, url_variable: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind decoy listener");
    let port = listener.local_addr().expect("listener address").port();
    listener
        .set_nonblocking(true)
        .expect("configure nonblocking listener");
    for (url, override_setting, reason) in [
        (
            OsString::from(format!("postgresql://fixture@127.0.0.2:{port}/probe")),
            Some(("PGHOSTADDR", "127.0.0.1")),
            "unset PGHOSTADDR".to_owned(),
        ),
        (
            OsString::from(format!("postgres://127.0.0.1:{port}/")),
            Some(("PGUSER", "other_database")),
            "unset PGUSER".to_owned(),
        ),
        (
            OsString::from(format!("http://fixture@127.0.0.1:{port}/probe")),
            None,
            format!("invalid {url_variable}"),
        ),
        (
            OsString::from_vec(
                b"postgres://probe:fixture_password_marker\xff@localhost/probe".to_vec(),
            ),
            None,
            format!("live tests require a Unicode {url_variable}"),
        ),
    ] {
        let mut command = Command::new(std::env::current_exe().expect("test binary"));
        for name in ["PGHOSTADDR", "PGHOST", "PGPORT", "PGDATABASE", "PGUSER"] {
            command.env_remove(name);
        }
        if let Some((name, value)) = override_setting {
            command.env(name, value);
        }
        let output = command
            .args(["--ignored", "--exact", test])
            .env(url_variable, url)
            .output()
            .expect("launch live fixture refusal probe");
        assert!(
            !output.status.success(),
            "live fixture accepted a refused target"
        );
        let diagnostics = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !diagnostics.contains("fixture_password_marker"),
            "URL leaked to output"
        );
        assert!(
            diagnostics.contains(&reason),
            "expected {reason}, got {diagnostics}"
        );
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock),
            "live fixture must refuse the target before opening any pool"
        );
    }
}
