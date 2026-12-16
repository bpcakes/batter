//! Uncancelled `Instant`-deadline sends without an `OperationContext`.
//! Prefer [`PreparedRequest::send_in`] and [`PreparedRequest::send_decided_in`] when
//! the `operation` feature is enabled so parent cancellation propagates into the exchange.

use crate::{
    decided::{DecidedExchange, Verdict},
    exchange::{Exchange, StartRefusal},
    limits::ResponseLimit,
    request::PreparedRequest,
    send,
};
use tokio::time::Instant;

/// Send `request` once on a fresh connection using a bare deadline without cancellation
/// propagation, finishing at least [`crate::RESERVE`] before `deadline`.
pub async fn send(request: PreparedRequest, deadline: Instant, limit: ResponseLimit) -> Exchange {
    send::run(
        request.client,
        request.request,
        deadline,
        limit,
        std::future::pending(),
        || false,
    )
    .await
}

/// Like [`send`], invoking `decide` after setup and immediately before handoff with `deadline`
/// minus [`crate::RESERVE`], without `OperationContext` cancellation propagation.
///
/// ```no_run
/// use batter_outbound_http::{
///     Client, ConnectTimeout, DecidedExchange, Handed, Origin, ResponseLimit, Verdict,
///     http::Method, low_level,
/// };
/// use std::time::Duration;
/// use tokio::time::Instant;
///
/// async fn still_authorized(_until: Instant) -> bool {
///     true
/// }
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let client = Client::new(
///     Origin::https("https://provider.example")?,
///     ConnectTimeout::new(Duration::from_secs(5))?,
/// )?;
/// let request = client.request(Method::POST, ["v1", "effects"]).prepare()?;
/// let deadline = Instant::now() + Duration::from_secs(10);
/// let limit = ResponseLimit::new(16 * 1024)?;
/// let outcome = low_level::send_decided(request, deadline, limit, async |exchange_deadline| {
///     if still_authorized(exchange_deadline).await {
///         Verdict::Allow("authorized")
///     } else {
///         Verdict::Refuse("revoked")
///     }
/// })
/// .await;
/// match outcome {
///     DecidedExchange::NotAsked(_) | DecidedExchange::Undecided(_) => {}
///     DecidedExchange::Refused(_why, _) => {}
///     DecidedExchange::AllowedUnsent(_grant, _unsent) => {}
///     DecidedExchange::Handed(_grant, Handed::Unknown(_) | Handed::PartialResponse(_)) => {}
///     DecidedExchange::Handed(_grant, Handed::Responded(_response)) => {}
/// }
/// # Ok(())
/// # }
/// ```
pub async fn send_decided<A, R>(
    request: PreparedRequest,
    deadline: Instant,
    limit: ResponseLimit,
    decide: impl AsyncFnOnce(Instant) -> Verdict<A, R>,
) -> DecidedExchange<A, R> {
    send::decided::run(
        request.client,
        request.request,
        deadline,
        limit,
        std::future::pending(),
        || false,
        move |exchange_deadline| {
            if Instant::now() >= exchange_deadline {
                Err(StartRefusal::DeadlineTooClose)
            } else {
                Ok(((), decide(exchange_deadline)))
            }
        },
    )
    .await
}
