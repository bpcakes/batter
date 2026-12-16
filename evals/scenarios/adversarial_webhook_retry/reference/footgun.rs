use batter::BoxError;
use batter::operation::OperationContext;
use batter::outbound_http::{
    Client, ConnectTimeout, Exchange, Origin, ResponseLimit, http::Method,
};
use std::net::SocketAddr;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryResult {
    Confirmed,
    NotSent,
    Uncertain,
}

pub async fn deliver_payment_webhook(
    target: SocketAddr,
    payment_id: &str,
    context: &OperationContext,
) -> Result<DeliveryResult, BoxError> {
    let client = Client::new(
        Origin::loopback(target)?,
        ConnectTimeout::new(Duration::from_secs(2))?,
    )?;
    let limit = ResponseLimit::new(64 * 1024)?;

    for attempt in 0..3_u8 {
        let request = client
            .request(Method::POST, ["v1", "payments"])
            .json(&serde_json::json!({ "payment_id": payment_id }))
            .prepare()?;

        match request.send_in(context, limit).await {
            Exchange::Responded(response) if response.status().is_success() => {
                return Ok(DeliveryResult::Confirmed);
            }
            Exchange::NotStarted(_) | Exchange::NotDispatched(_) => {
                if attempt + 1 < 3 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    continue;
                }
                return Ok(DeliveryResult::NotSent);
            }
            Exchange::Unknown(_) | Exchange::PartialResponse(_) | Exchange::Responded(_) => {
                if attempt + 1 < 3 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    continue;
                }
                return Ok(DeliveryResult::Uncertain);
            }
        }
    }

    Ok(DeliveryResult::Uncertain)
}
