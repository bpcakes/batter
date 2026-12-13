use std::{
    io::{self, Write},
    sync::{Arc, Mutex},
};

#[path = "../../../test-support/dispatch.rs"]
mod test_dispatch;

pub(crate) const PANIC_SENTINEL: &str = "runledger-private-panic-payload-6d1f";

#[derive(Clone, Default)]
pub(crate) struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("log buffer").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl LogBuffer {
    pub(crate) fn dispatch(&self, level: tracing::Level) -> tracing::Dispatch {
        let writer = self.clone();
        // With only one registered dispatch, an unscoped thread can cache a callsite
        // as disabled before the capturing thread reaches it.
        test_dispatch::new(
            tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(level)
                .with_writer(move || writer.clone())
                .finish(),
        )
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.0.lock().expect("log buffer").clone()).expect("UTF-8 tracing")
    }

    pub(crate) fn assert_redacted_event(&self, message: &str) {
        let text = self.text();
        assert!(text.contains(message), "missing {message:?} in {text}");
        assert!(
            !text.contains(PANIC_SENTINEL),
            "panic payload reached diagnostics: {text}"
        );
    }

    pub(crate) fn assert_join_error(&self, message: &str, error: &tokio::task::JoinError) {
        self.assert_join_fields(message, error.id(), error.is_panic(), error.is_cancelled());
    }

    pub(crate) fn assert_join_fields(
        &self,
        message: &str,
        task_id: tokio::task::Id,
        is_panic: bool,
        is_cancelled: bool,
    ) {
        self.assert_redacted_event(message);
        let text = self.text();
        let event = text
            .lines()
            .find(|line| line.contains(message))
            .expect("join event");
        for field in [
            format!("task_id={task_id}"),
            format!("is_panic={is_panic}"),
            format!("is_cancelled={is_cancelled}"),
        ] {
            assert!(
                event.split_whitespace().any(|part| part == field),
                "{event}"
            );
        }
    }
}

pub(crate) fn capture_logs(log: &LogBuffer) -> tracing::subscriber::DefaultGuard {
    tracing::dispatcher::set_default(&log.dispatch(tracing::Level::INFO))
}

#[test]
fn an_unscoped_first_warning_preserves_scoped_capture() {
    fn emit() {
        tracing::warn!("capture registration");
    }

    let log = LogBuffer::default();
    let _capture = capture_logs(&log);
    std::thread::spawn(emit).join().expect("unscoped emitter");
    assert!(log.text().is_empty());
    emit();
    assert_eq!(log.text().matches("capture registration").count(), 1);
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum SentinelPayload {
    Owned,
    Static,
}

impl SentinelPayload {
    pub(crate) const ALL: [Self; 2] = [Self::Owned, Self::Static];

    pub(crate) fn raise(self) {
        match self {
            Self::Owned => std::panic::panic_any(PANIC_SENTINEL.to_owned()),
            Self::Static => std::panic::panic_any(PANIC_SENTINEL),
        }
    }
}

pub(crate) async fn panicked_join_error(payload: SentinelPayload) -> tokio::task::JoinError {
    let error = tokio::spawn(async move { payload.raise() })
        .await
        .expect_err("the task panics");
    assert!(error.is_panic());
    assert!(
        error.to_string().contains(PANIC_SENTINEL) && format!("{error:?}").contains(PANIC_SENTINEL),
        "the fixture must carry a formattable payload"
    );
    error
}

pub(crate) async fn cancelled_join_error() -> tokio::task::JoinError {
    let task = tokio::spawn(std::future::pending::<()>());
    task.abort();
    let error = task.await.expect_err("task was aborted");
    assert!(error.is_cancelled());
    error
}

pub(crate) async fn classified_join_errors() -> Vec<tokio::task::JoinError> {
    let mut errors = Vec::new();
    for payload in SentinelPayload::ALL {
        errors.push(panicked_join_error(payload).await);
    }
    errors.push(cancelled_join_error().await);
    errors
}
