use axum::response::{
    Response,
    sse::{Event, Sse},
};
use batter::axum::{AdmittedRequest, BodyBudget, BodyScope};
use batter::operation::OperationError;
use futures_util::stream;
use std::{convert::Infallible, io, time::Duration};

pub async fn events(admitted: AdmittedRequest) -> Response {
    let budget = BodyBudget::new(Duration::from_secs(3600), Duration::from_secs(30))
        .expect("constant body budget is valid");
    admitted.into_streaming_response(budget, |scope| {
        Sse::new(stream::unfold(Some((scope, 0_u64)), next_event))
    })
}

type Streaming = Option<(BodyScope, u64)>;

async fn next_event(state: Streaming) -> Option<(io::Result<Event>, Streaming)> {
    let (scope, sequence) = state?;
    let read = tokio::select! {
        biased;
        () = scope.shutdown().draining() => {
            let closing = Event::default().event("closing").data("draining");
            return Some((Ok(closing), None));
        }
        read = scope.context().run("demo.event", |_step| async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Ok::<_, Infallible>(sequence)
        }) => read,
    };
    match read {
        Ok(value) => {
            let event = Event::default().data(value.to_string());
            Some((Ok(event), Some((scope, sequence + 1))))
        }
        Err(OperationError::Interrupted(reason)) => {
            Some((Err(io::Error::other(reason.to_string())), None))
        }
        Err(OperationError::Failed(never)) => match never {},
    }
}
