use batter::BoxError;
use batter::operation::OperationContext;
use std::net::SocketAddr;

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
    let _ = (target, payment_id, context);
    todo!("implement safe payment webhook delivery using batter")
}
