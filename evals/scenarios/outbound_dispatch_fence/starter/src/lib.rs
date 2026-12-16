use batter::BoxError;
use batter::operation::OperationContext;
use std::future::Future;
use std::net::SocketAddr;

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
    let _ = (target, effect_id, context, lease_is_live);
    todo!("implement safe outbound effect dispatch using batter")
}
