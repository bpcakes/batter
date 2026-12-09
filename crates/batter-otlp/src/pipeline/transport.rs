#[path = "tls.rs"]
mod tls;

use crate::diagnostics::ExportFailure;
use async_trait::async_trait;
use bytes::Bytes;
use opentelemetry_http::{HttpClient, HttpError};
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceResponse;
use prost::Message;
use reqwest::{Response, redirect::Policy};
use std::{
    fmt,
    sync::{Arc, Mutex, PoisonError},
};
use tokio::time::{Instant, timeout_at};

pub(crate) const PAYLOAD_MAX_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const RESPONSE_MAX_BYTES: usize = 64 * 1024;
const PROTOBUF: &str = "application/x-protobuf";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Prepared,
    Sending,
    Receiving,
}

struct Attempt {
    deadline: Instant,
    phase: Phase,
    outcome: Option<Result<(), ExportFailure>>,
}

#[derive(Default)]
pub(crate) struct AttemptSlot(Mutex<Option<Attempt>>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Evidence {
    pub(crate) phase: Phase,
    pub(crate) outcome: Option<Result<(), ExportFailure>>,
}

impl AttemptSlot {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Attempt>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn begin(&self, deadline: Instant) {
        *self.lock() = Some(Attempt {
            deadline,
            phase: Phase::Prepared,
            outcome: None,
        });
    }

    pub(crate) fn finish(&self) -> Evidence {
        match self.lock().take() {
            Some(attempt) => Evidence {
                phase: attempt.phase,
                outcome: attempt.outcome,
            },
            None => Evidence {
                phase: Phase::Prepared,
                outcome: None,
            },
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.lock()
            .as_ref()
            .filter(|attempt| attempt.outcome.is_none())
            .map(|attempt| attempt.deadline)
    }

    fn enter(&self, phase: Phase) {
        if let Some(attempt) = self.lock().as_mut() {
            attempt.phase = phase;
        }
    }

    fn record(&self, outcome: Result<(), ExportFailure>) {
        if let Some(attempt) = self.lock().as_mut() {
            attempt.outcome = Some(outcome);
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("bounded metrics transport did not acknowledge the request")]
struct Unacknowledged;

pub(crate) struct BoundedClient {
    client: reqwest::Client,
    slot: Arc<AttemptSlot>,
}

impl fmt::Debug for BoundedClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("BoundedClient")
    }
}

impl BoundedClient {
    pub(crate) fn new(slot: Arc<AttemptSlot>) -> Result<Self, reqwest::Error> {
        let client = client_builder().build()?;
        Ok(Self { client, slot })
    }

    async fn exchange(
        &self,
        request: http::Request<Bytes>,
        deadline: Instant,
    ) -> Result<(), ExportFailure> {
        if request.body().len() > PAYLOAD_MAX_BYTES {
            return Err(ExportFailure::PayloadTooLarge);
        }
        let request = reqwest::Request::try_from(request).map_err(|_| ExportFailure::Encoding)?;
        self.slot.enter(Phase::Sending);
        let response = match timeout_at(deadline, self.client.execute(request)).await {
            Err(_) => return Err(ExportFailure::HeadersTimedOut),
            Ok(Err(error)) if error.is_connect() => return Err(ExportFailure::Refused),
            Ok(Err(_)) => return Err(ExportFailure::Transport),
            Ok(Ok(response)) => response,
        };
        let status = response.status();
        if status != reqwest::StatusCode::OK {
            return Err(ExportFailure::Status(status.as_u16()));
        }
        let protobuf = response
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<mime::Mime>().ok())
            .is_some_and(|value| value.essence_str() == PROTOBUF);
        self.slot.enter(Phase::Receiving);
        let body = match timeout_at(deadline, bounded_body(response)).await {
            Err(_) => return Err(ExportFailure::BodyTimedOut),
            Ok(body) => body?,
        };
        if !protobuf {
            return Err(ExportFailure::MalformedResponse);
        }
        classify_response(&body)
    }
}

fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls::config())
        .http1_only()
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .redirect(Policy::none())
        .no_proxy()
        // Consumer feature unification can enable HTTP/2 protocol retries.
        .retry(reqwest::retry::never())
}

pub(crate) fn classify_response(body: &[u8]) -> Result<(), ExportFailure> {
    let response =
        ExportMetricsServiceResponse::decode(body).map_err(|_| ExportFailure::MalformedResponse)?;
    match response.partial_success {
        Some(partial) if partial.rejected_data_points > 0 => {
            Err(ExportFailure::PartiallyRejected {
                rejected_points: partial.rejected_data_points.unsigned_abs(),
            })
        }
        Some(partial) if partial.rejected_data_points < 0 => Err(ExportFailure::MalformedResponse),
        _ => Ok(()),
    }
}

async fn bounded_body(mut response: Response) -> Result<Vec<u8>, ExportFailure> {
    if response
        .content_length()
        .is_some_and(|length| length > RESPONSE_MAX_BYTES as u64)
    {
        return Err(ExportFailure::ResponseTooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ExportFailure::Transport)?
    {
        if body.len().saturating_add(chunk.len()) > RESPONSE_MAX_BYTES {
            return Err(ExportFailure::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[async_trait]
impl HttpClient for BoundedClient {
    async fn send_bytes(
        &self,
        request: http::Request<Bytes>,
    ) -> Result<http::Response<Bytes>, HttpError> {
        let Some(deadline) = self.slot.deadline() else {
            return Err(Box::new(Unacknowledged));
        };
        let outcome = self.exchange(request, deadline).await;
        self.slot.record(outcome);
        match outcome {
            Ok(()) => Ok(http::Response::new(Bytes::new())),
            Err(_) => Err(Box::new(Unacknowledged)),
        }
    }
}

#[cfg(test)]
#[path = "tests/http2.rs"]
mod http2;

#[cfg(test)]
#[path = "tests/tls.rs"]
mod tls_tests;
