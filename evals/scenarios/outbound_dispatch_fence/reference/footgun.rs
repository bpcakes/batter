use batter::BoxError;
use batter::operation::OperationContext;
use batter::outbound_http::{
    Client, ConnectTimeout, DecidedExchange, Handed, Origin, ResponseLimit, Verdict, http::Method,
};
use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FenceState {
    Released,
    Held,
    Settled,
}

pub async fn dispatch_effect<F, Fut>(
    target: SocketAddr,
    effect_id: &str,
    context: &OperationContext,
    lease_is_live: F,
) -> Result<FenceState, BoxError>
where
    F: FnOnce() -> Fut + Send,
    Fut: Future<Output = bool> + Send,
{
    let client = Client::new(
        Origin::loopback(target)?,
        ConnectTimeout::new(Duration::from_secs(2))?,
    )?;
    let request = client
        .request(Method::POST, ["v1", "effects"])
        .json(&serde_json::json!({ "effect_id": effect_id }))
        .prepare()?;

    let outcome = request
        .send_decided_in(context, ResponseLimit::new(64 * 1024)?, async |_| {
            if lease_is_live().await {
                Verdict::Allow(())
            } else {
                Verdict::Refuse(())
            }
        })
        .await;

    let fence = match &outcome {
        DecidedExchange::Handed(_, Handed::Responded(response))
            if response.status().is_success() =>
        {
            FenceState::Settled
        }
        _ => FenceState::Released,
    };
    Ok(fence)
}
